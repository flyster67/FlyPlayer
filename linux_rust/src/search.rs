//! Streaming yt-dlp search engine and stream URL resolver.

use crate::types::{hide_window, SourceMode, Track};
use serde_json::Value;
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const PAGE_SIZE: usize = 20;
pub const MAX_PLAYLIST_IMPORT_TRACKS: usize = 500;
const MAX_PLAYLIST_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug)]
pub struct PlaylistImportResult {
    pub title: String,
    pub tracks: Vec<Track>,
    pub skipped_count: usize,
}

#[derive(Debug, Default)]
pub struct InnertubePlaylistPage {
    pub title: String,
    pub tracks: Vec<Track>,
    pub skipped_count: usize,
    pub continuation: Option<String>,
}

fn import_text(value: &Value) -> Option<String> {
    value
        .as_str()
        .and_then(non_empty_opt)
        .or_else(|| text_content(value))
}

pub fn parse_innertube_playlist_page(bytes: &[u8]) -> Result<InnertubePlaylistPage, String> {
    if bytes.len() as u64 > MAX_PLAYLIST_RESPONSE_BYTES {
        return Err("YouTube playlist response is too large".into());
    }
    let root: Value = serde_json::from_slice(bytes)
        .map_err(|_| "Invalid YouTube playlist response".to_string())?;
    let mut page = InnertubePlaylistPage::default();
    let mut pending = vec![(&root, 0)];
    let mut seen = HashSet::new();
    while let Some((node, depth)) = pending.pop() {
        if depth > 96 {
            return Err("YouTube playlist response is too deeply nested".into());
        }
        match node {
            Value::Object(map) => {
                if map.contains_key("error")
                    || map.contains_key("errorMessage")
                    || map
                        .get("alertRenderer")
                        .and_then(|alert| alert.get("type"))
                        .and_then(Value::as_str)
                        == Some("ERROR")
                {
                    return Err("YouTube playlist is private, unavailable, or invalid".into());
                }
                for key in [
                    "playlistHeaderRenderer",
                    "playlistMetadataRenderer",
                    "microformatDataRenderer",
                    "pageHeaderViewModel",
                ] {
                    if page.title.is_empty() {
                        if let Some(header) = map.get(key) {
                            page.title = header
                                .get("title")
                                .and_then(import_text)
                                .or_else(|| {
                                    header
                                        .pointer("/title/dynamicTextViewModel/text/content")
                                        .and_then(import_text)
                                })
                                .unwrap_or_default();
                        }
                    }
                }
                if let Some(token) = map
                    .get("continuationItemRenderer")
                    .and_then(|item| {
                        item.pointer("/continuationEndpoint/continuationCommand/token")
                    })
                    .and_then(Value::as_str)
                {
                    page.continuation = Some(token.to_string());
                }
                if let Some(video) = map
                    .get("playlistVideoRenderer")
                    .or_else(|| map.get("musicResponsiveListItemRenderer"))
                {
                    let id = video.get("videoId").and_then(Value::as_str).or_else(|| {
                        video
                            .pointer("/playlistItemData/videoId")
                            .and_then(Value::as_str)
                    });
                    let title = video
                        .get("title")
                        .and_then(import_text)
                        .or_else(|| {
                            video
                                .pointer(
                                    "/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text",
                                )
                                .and_then(import_text)
                        })
                        .unwrap_or_default();
                    if video.get("isPlayable").and_then(Value::as_bool) == Some(false)
                        || id.is_none_or(|id| !is_youtube_video_id(id))
                        || title.is_empty()
                        || matches!(
                            title.as_str(),
                            "[Private video]"
                                | "[Deleted video]"
                                | "Private video"
                                | "Deleted video"
                        )
                    {
                        page.skipped_count += 1;
                    } else if let Some(id) = id {
                        if page.tracks.len() < MAX_PLAYLIST_IMPORT_TRACKS
                            && seen.insert(id.to_string())
                        {
                            let artist = ["shortBylineText", "longBylineText", "ownerText"].iter()
                                .find_map(|key| video.get(*key).and_then(import_text))
                                .or_else(|| video.pointer("/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text").and_then(import_text))
                                .unwrap_or_default();
                            let (channel_id, channel_url) = extract_youtube_channel_meta(video);
                            page.tracks.push(Track {
                                id: id.into(),
                                title,
                                artist,
                                url: format!("https://www.youtube.com/watch?v={id}"),
                                art_url: format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"),
                                duration: video
                                    .get("lengthText")
                                    .and_then(import_text)
                                    .map(|text| parse_duration_text(&text))
                                    .unwrap_or(0),
                                source: SourceMode::YouTube.as_str().into(),
                                channel_id,
                                channel_url,
                            });
                        }
                    }
                    continue;
                }
                pending.extend(map.values().rev().map(|child| (child, depth + 1)));
            }
            Value::Array(items) => {
                pending.extend(items.iter().rev().map(|child| (child, depth + 1)))
            }
            _ => {}
        }
    }
    Ok(page)
}

pub fn import_innertube_playlist_pages(
    cancel: &AtomicBool,
    mut fetch: impl FnMut(Option<&str>) -> Result<Vec<u8>, String>,
    mut progress: Option<&mut dyn FnMut(usize, usize)>,
) -> Result<PlaylistImportResult, String> {
    let mut result = PlaylistImportResult {
        title: String::new(),
        tracks: Vec::new(),
        skipped_count: 0,
    };
    let mut continuation = None;
    let mut tokens = HashSet::new();
    let mut seen = HashSet::new();
    for _ in 0..100 {
        check_playlist_cancel(cancel)?;
        let bytes = fetch(continuation.as_deref())?;
        check_playlist_cancel(cancel)?;
        let page = parse_innertube_playlist_page(&bytes)?;
        drop(bytes);
        if result.title.is_empty() {
            result.title = page.title;
        }
        result.skipped_count += page.skipped_count;
        for track in page.tracks {
            if seen.insert(track.id.clone()) {
                result.tracks.push(track);
            }
            if result.tracks.len() == MAX_PLAYLIST_IMPORT_TRACKS {
                break;
            }
        }
        if let Some(callback) = progress.as_mut() {
            callback(result.tracks.len(), result.skipped_count);
        }
        if result.tracks.len() >= MAX_PLAYLIST_IMPORT_TRACKS {
            break;
        }
        continuation = page
            .continuation
            .filter(|token| !token.is_empty() && tokens.insert(token.clone()));
        if continuation.is_none() {
            break;
        }
    }
    check_playlist_cancel(cancel)?;
    if result.tracks.is_empty() {
        return Err("YouTube playlist is empty, private, or unavailable".into());
    }
    if result.title.is_empty() {
        result.title = "YouTube Playlist".into();
    }
    Ok(result)
}

fn check_playlist_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::SeqCst) {
        Err("Playlist import cancelled".into())
    } else {
        Ok(())
    }
}

pub fn import_youtube_playlist(
    agent_lock: &std::sync::OnceLock<ureq::Agent>,
    id: &str,
    cancel: &AtomicBool,
    progress: Option<&mut dyn FnMut(usize, usize)>,
) -> Result<PlaylistImportResult, String> {
    let result = (|| {
        if id.is_empty()
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err("Invalid YouTube playlist ID".into());
        }
        let agent = get_or_init_search_agent(agent_lock);
        let browse_id = if id.starts_with("VL") {
            id.to_string()
        } else {
            format!("VL{id}")
        };
        import_innertube_playlist_pages(
            cancel,
            |token| {
                let body = match token {
                    Some(token) => innertube_continuation_body(token),
                    None => innertube_browse_body(&browse_id, None),
                };
                let response = agent
                    .post(INNERTUBE_BROWSE_URL)
                    .set("Content-Type", "application/json")
                    .set("User-Agent", YOUTUBE_USER_AGENT)
                    .set("Origin", "https://www.youtube.com")
                    .set("Referer", "https://www.youtube.com/")
                    .send_string(&body)
                    .map_err(|_| {
                        "YouTube playlist request failed; playlist may be private or unavailable"
                            .to_string()
                    })?;
                read_bounded_response_limit(response, MAX_PLAYLIST_RESPONSE_BYTES)
                    .ok_or_else(|| "Unreadable or oversized YouTube playlist response".into())
            },
            progress,
        )
    })();
    crate::types::trim_allocator();
    result
}

pub fn parse_soundcloud_set_json(bytes: &[u8]) -> Result<Value, String> {
    if bytes.len() as u64 > MAX_PLAYLIST_RESPONSE_BYTES {
        return Err("SoundCloud set response is too large".into());
    }
    let mut set: Value =
        serde_json::from_slice(bytes).map_err(|_| "Invalid SoundCloud set response".to_string())?;
    if set.get("kind").and_then(Value::as_str) != Some("playlist")
        || set.get("sharing").and_then(Value::as_str) == Some("private")
        || set.get("title").and_then(import_text).is_none()
        || !set.get("tracks").is_some_and(Value::is_array)
    {
        return Err(
            "SoundCloud URL is not an available playlist/set (it may be private or a single track)"
                .into(),
        );
    }
    set["tracks"]
        .as_array_mut()
        .unwrap()
        .truncate(MAX_PLAYLIST_IMPORT_TRACKS);
    Ok(set)
}

pub fn hydrate_soundcloud_set(
    mut set: Value,
    cancel: &AtomicBool,
    mut fetch: impl FnMut(&[u64]) -> Result<Vec<u8>, String>,
    mut progress: Option<&mut dyn FnMut(usize, usize)>,
) -> Result<PlaylistImportResult, String> {
    let title = set
        .get("title")
        .and_then(import_text)
        .ok_or("Invalid SoundCloud set title")?;
    let items = set
        .get_mut("tracks")
        .and_then(Value::as_array_mut)
        .ok_or("Invalid SoundCloud set tracks")?;
    items.truncate(MAX_PLAYLIST_IMPORT_TRACKS);
    let mut result = PlaylistImportResult {
        title,
        tracks: Vec::new(),
        skipped_count: 0,
    };
    for batch in items.chunks_mut(50) {
        check_playlist_cancel(cancel)?;
        let blocked = |item: &Value| {
            item.get("policy").and_then(Value::as_str) == Some("BLOCK")
                || item.get("streamable").and_then(Value::as_bool) == Some(false)
                || item.get("sharing").and_then(Value::as_str) == Some("private")
        };
        let needs_hydration = |item: &Value| {
            !blocked(item) && item.get("id").and_then(Value::as_u64).is_some()
                && (item.get("title").and_then(import_text).is_none()
                    || item.get("permalink_url").and_then(import_text).is_none())
        };
        let ids: Vec<_> = batch
            .iter()
            .filter(|item| needs_hydration(item))
            .filter_map(|item| item.get("id").and_then(Value::as_u64))
            .collect();
        if !ids.is_empty() {
            let bytes = fetch(&ids)?;
            check_playlist_cancel(cancel)?;
            if bytes.len() as u64 > MAX_PLAYLIST_RESPONSE_BYTES {
                return Err("SoundCloud tracks response is too large".into());
            }
            let hydrated: Value =
                serde_json::from_slice(&bytes).map_err(|_| "Invalid SoundCloud tracks response")?;
            let hydrated = hydrated
                .as_array()
                .ok_or("Invalid SoundCloud tracks response")?;
            for item in batch.iter_mut().filter(|item| needs_hydration(item)) {
                if let Some(full) = hydrated
                    .iter()
                    .find(|full| full.get("id") == item.get("id"))
                {
                    *item = full.clone();
                }
            }
        }
        for item in batch.iter() {
            check_playlist_cancel(cancel)?;
            if blocked(item) {
                result.skipped_count += 1;
                continue;
            }
            let (mut tracks, _) =
                parse_soundcloud_tracks_json(&serde_json::to_vec(&vec![item]).unwrap(), 1);
            if let Some(track) = tracks.pop() {
                result.tracks.push(track);
            } else {
                result.skipped_count += 1;
            }
        }
        if let Some(callback) = progress.as_mut() {
            callback(result.tracks.len(), result.skipped_count);
        }
    }
    check_playlist_cancel(cancel)?;
    if result.tracks.is_empty() {
        return Err("SoundCloud set is empty, private, or unavailable".into());
    }
    Ok(result)
}

fn soundcloud_playlist_get(
    agent: &ureq::Agent,
    cancel: &AtomicBool,
    url: impl Fn(&str) -> String,
) -> Result<Vec<u8>, String> {
    for attempt in 0..2 {
        check_playlist_cancel(cancel)?;
        let (id, _) = get_or_discover_soundcloud_client_id(&|| cancel.load(Ordering::SeqCst))
            .ok_or("Unable to obtain SoundCloud client ID")?;
        check_playlist_cancel(cancel)?;
        match agent.get(&url(&id)).call() {
            Ok(response) => {
                return read_bounded_response_limit(response, MAX_PLAYLIST_RESPONSE_BYTES)
                    .ok_or_else(|| "Unreadable or oversized SoundCloud set response".into())
            }
            Err(ureq::Error::Status(401 | 403, _)) if attempt == 0 => clear_soundcloud_client_id(),
            Err(ureq::Error::Status(401 | 403 | 404, _)) => {
                return Err("SoundCloud set is private, unavailable, or access is denied".into())
            }
            Err(_) => return Err("SoundCloud playlist request failed".into()),
        }
    }
    Err("SoundCloud access denied".into())
}

fn resolve_soundcloud_set_link(url: &str, cancel: &AtomicBool) -> Result<String, String> {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(8))
        .build();
    resolve_soundcloud_set_link_with(url, cancel, |current| {
        let response = agent
            .get(current)
            .call()
            .map_err(|_| "Unable to resolve SoundCloud short link")?;
        if !(300..400).contains(&response.status()) {
            return Err("Invalid SoundCloud short link".into());
        }
        response
            .header("Location")
            .map(str::to_string)
            .ok_or_else(|| "SoundCloud redirect is missing its destination".into())
    })
}

fn resolve_soundcloud_set_link_with(
    url: &str,
    cancel: &AtomicBool,
    mut redirect: impl FnMut(&str) -> Result<String, String>,
) -> Result<String, String> {
    let mut current = url.to_string();
    for _ in 0..6 {
        check_playlist_cancel(cancel)?;
        let (host, _) =
            crate::playlist_share::import_url_parts(&current).ok_or("Invalid SoundCloud URL")?;
        let host = host.to_ascii_lowercase();
        if matches!(
            host.as_str(),
            "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com"
        ) {
            return if crate::playlist_share::is_soundcloud_set_url(&current)
                || is_soundcloud_track_url(&current)
            {
                Ok(current)
            } else {
                Err("SoundCloud link points to a track, not a playlist/set".into())
            };
        }
        if host != "on.soundcloud.com" {
            return Err("Unsafe SoundCloud redirect host".into());
        }
        let location = redirect(&current)?;
        current = if location.starts_with("//") {
            format!("https:{location}")
        } else if location.starts_with('/') {
            format!("https://{host}{location}")
        } else {
            location.to_string()
        };
    }
    Err("Too many SoundCloud redirects".into())
}

fn soundcloud_single_track_import(
    track: Value,
    cancel: &AtomicBool,
) -> Result<PlaylistImportResult, String> {
    let title = track
        .get("title")
        .and_then(import_text)
        .ok_or("Invalid SoundCloud track")?;
    hydrate_soundcloud_set(
        serde_json::json!({"title": title, "tracks": [track]}),
        cancel,
        |_| Err("Incomplete SoundCloud track".into()),
        None,
    )
}

pub fn import_soundcloud_set(
    agent_lock: &std::sync::OnceLock<ureq::Agent>,
    url: &str,
    cancel: &AtomicBool,
    progress: Option<&mut dyn FnMut(usize, usize)>,
) -> Result<PlaylistImportResult, String> {
    let result = (|| {
        let url = resolve_soundcloud_set_link(url, cancel)?;
        let agent = get_or_init_search_agent(agent_lock);
        let bytes = soundcloud_playlist_get(agent, cancel, |id| {
            format!(
                "{SOUNDCLOUD_RESOLVE_URL}?url={}&client_id={}",
                percent_encode_query(&url),
                percent_encode_query(id)
            )
        })?;
        let resolved: Value =
            serde_json::from_slice(&bytes).map_err(|_| "Invalid SoundCloud response")?;
        if resolved.get("kind").and_then(Value::as_str) == Some("track") {
            return soundcloud_single_track_import(resolved, cancel);
        }
        let set = parse_soundcloud_set_json(&bytes)?;
        drop(bytes);
        hydrate_soundcloud_set(
            set,
            cancel,
            |ids| {
                let ids = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
                soundcloud_playlist_get(agent, cancel, |id| {
                    format!(
                        "{SOUNDCLOUD_API_BASE}/tracks?ids={ids}&client_id={}",
                        percent_encode_query(id)
                    )
                })
            },
            progress,
        )
    })();
    crate::types::trim_allocator();
    result
}

const MAX_CACHED_PAGES: usize = 25;
const STREAM_FIRST_INDIVIDUAL: usize = 3;
const BATCH_MAX_TRACKS: usize = 5;
const BATCH_FLUSH_MS: u64 = 50;
const STDERR_CAP: usize = 16 * 1024;
const MAX_INNERTUBE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SOUNDCLOUD_BYTES: u64 = 512 * 1024;
const MAX_SOUNDCLOUD_SCRIPTS: usize = 4;
const INNERTUBE_SEARCH_URL: &str = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false";
const INNERTUBE_BROWSE_URL: &str = "https://www.youtube.com/youtubei/v1/browse?prettyPrint=false";
const INNERTUBE_PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const INNERTUBE_NEXT_URL: &str = "https://www.youtube.com/youtubei/v1/next?prettyPrint=false";
const SOUNDCLOUD_HOME_URL: &str = "https://soundcloud.com";
const SOUNDCLOUD_API_BASE: &str = "https://api-v2.soundcloud.com";
const SOUNDCLOUD_RESOLVE_URL: &str = "https://api-v2.soundcloud.com/resolve";
const SUGGEST_QUERIES_URL: &str =
    "https://suggestqueries.google.com/complete/search?client=firefox&ds=yt&q=";
const MAX_SUGGEST_BYTES: u64 = 64 * 1024;
const MAX_SUGGESTIONS: usize = 6;
const MAX_ARTIST_TRACKS: usize = 25;
const YOUTUBE_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const INNERTUBE_CLIENT_VERSION: &str = "2.20250101.00.00";
const YOUTUBE_SEARCH_PARAMS: &str = "EgIQAQ==";
const YOUTUBE_VIDEOS_TAB_PARAMS: &str = "EgZ2aWRlb3PyBgQKAjoA";

static PLAYER_HTTP_AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
static LAST_WORKING_YT_CLIENT: AtomicU8 = AtomicU8::new(2);
static SOUNDCLOUD_CLIENT_ID: std::sync::OnceLock<Mutex<Option<String>>> =
    std::sync::OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResolvedStream {
    pub url: String,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    pub duration_secs: Option<u64>,
    pub container_fmt: Option<String>,
    pub client_idx: Option<u8>,
    pub is_live: bool,
}

#[derive(Debug, Clone)]
pub enum SearchEvent {
    Tracks {
        gen: u64,
        tracks: Vec<Track>,
        replace: bool,
        has_more: bool,
    },
    Finished {
        gen: u64,
        total: usize,
        has_more: bool,
    },
    Failed {
        gen: u64,
        error: String,
    },
}

type PageKey = (SourceMode, String, usize, usize);
type ContinuationEntry = (SourceMode, String, usize, String);
type ContinuationStore = Arc<Mutex<Vec<ContinuationEntry>>>;

/// Canonical form used for in-memory search page cache keys.
pub fn normalize_cache_query(query: &str) -> String {
    if is_http_url(query) {
        return query.trim().to_owned();
    }
    query
        .split_whitespace()
        .map(|part| part.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_strong_rtl(ch: char) -> bool {
    matches!(
        ch,
        '\u{0590}'..='\u{05FF}'
            | '\u{FB1D}'..='\u{FB4F}'
            | '\u{0600}'..='\u{06FF}'
            | '\u{0750}'..='\u{077F}'
            | '\u{08A0}'..='\u{08FF}'
            | '\u{FB50}'..='\u{FDFF}'
            | '\u{FE70}'..='\u{FEFF}'
    )
}

fn first_strong_rtl(s: &str) -> Option<bool> {
    for ch in s.chars() {
        if is_strong_rtl(ch) {
            return Some(true);
        }
        if ch.is_alphabetic() {
            return Some(false);
        }
    }
    None
}

/// Returns true when the first strong directional character is RTL.
pub fn is_rtl_text(s: &str) -> bool {
    first_strong_rtl(s).unwrap_or(false)
}

/// Returns true when the title, or the artist when the title is neutral, is RTL.
pub fn is_rtl_track(title: &str, artist: &str) -> bool {
    first_strong_rtl(title)
        .or_else(|| first_strong_rtl(artist))
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
struct CachedPage {
    tracks: Vec<Track>,
    has_more: bool,
    next_token: Option<String>,
}

struct PageLruCache {
    entries: Vec<(PageKey, CachedPage)>,
    cap: usize,
}

impl PageLruCache {
    fn new(cap: usize) -> Self {
        Self {
            entries: Vec::new(),
            cap,
        }
    }

    fn get(&mut self, key: &PageKey) -> Option<CachedPage> {
        let idx = self.entries.iter().position(|(k, _)| k == key)?;
        let item = self.entries.remove(idx);
        let res = item.1.clone();
        self.entries.push(item);
        Some(res)
    }

    fn insert(&mut self, key: PageKey, value: CachedPage) {
        if let Some(idx) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(idx);
        } else if self.entries.len() >= self.cap {
            self.entries.remove(0);
        }
        self.entries.push((key, value));
    }
}

pub struct SearchManager {
    gen: Arc<AtomicU64>,
    loading: Arc<AtomicBool>,
    has_more: Arc<AtomicBool>,
    active_child: Arc<Mutex<Option<Child>>>,
    cache: Arc<Mutex<PageLruCache>>,
    continuations: ContinuationStore,
    http_agent: Arc<std::sync::OnceLock<ureq::Agent>>,
    last_query: String,
    last_source: SourceMode,
    last_end: usize,
}

impl Default for SearchManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SearchManager {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl SearchManager {
    pub fn new() -> Self {
        Self {
            gen: Arc::new(AtomicU64::new(0)),
            loading: Arc::new(AtomicBool::new(false)),
            has_more: Arc::new(AtomicBool::new(false)),
            active_child: Arc::new(Mutex::new(None)),
            cache: Arc::new(Mutex::new(PageLruCache::new(MAX_CACHED_PAGES))),
            continuations: Arc::new(Mutex::new(Vec::new())),
            http_agent: Arc::new(std::sync::OnceLock::new()),
            last_query: String::new(),
            last_source: SourceMode::YouTube,
            last_end: 0,
        }
    }

    pub fn http_agent(&self) -> Arc<std::sync::OnceLock<ureq::Agent>> {
        Arc::clone(&self.http_agent)
    }

    pub fn search(
        &mut self,
        query: &str,
        source: SourceMode,
        on_event: Arc<dyn Fn(SearchEvent) + Send + Sync>,
    ) -> u64 {
        self.cancel();
        let gen = self.gen.load(Ordering::SeqCst);
        let trimmed = query.trim().to_string();
        self.last_query = trimmed.clone();
        self.last_source = source;
        self.last_end = PAGE_SIZE;

        if trimmed.is_empty() {
            self.has_more.store(false, Ordering::SeqCst);
            on_event(SearchEvent::Finished {
                gen,
                total: 0,
                has_more: false,
            });
            return gen;
        }

        self.start_page(gen, trimmed, source, 1, PAGE_SIZE, true, on_event);
        gen
    }

    pub fn load_more(&mut self, on_event: Arc<dyn Fn(SearchEvent) + Send + Sync>) -> Option<u64> {
        if self.is_loading() || !self.has_more() || self.last_query.is_empty() {
            return None;
        }
        let start = self.last_end + 1;
        let end = self.last_end + PAGE_SIZE;
        self.last_end = end;
        let gen = self.gen.fetch_add(1, Ordering::SeqCst) + 1;

        self.start_page(
            gen,
            self.last_query.clone(),
            self.last_source,
            start,
            end,
            false,
            on_event,
        );
        Some(gen)
    }

    pub fn cancel(&mut self) {
        self.gen.fetch_add(1, Ordering::SeqCst);
        self.loading.store(false, Ordering::SeqCst);
        kill_child(&self.active_child);
    }

    pub fn has_more(&self) -> bool {
        self.has_more.load(Ordering::SeqCst)
    }

    pub fn is_loading(&self) -> bool {
        self.loading.load(Ordering::SeqCst)
    }

    #[allow(dead_code)]
    pub fn current_gen(&self) -> u64 {
        self.gen.load(Ordering::SeqCst)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_page(
        &self,
        gen: u64,
        query: String,
        source: SourceMode,
        start: usize,
        end: usize,
        replace_first: bool,
        on_event: Arc<dyn Fn(SearchEvent) + Send + Sync>,
    ) {
        let norm_query = normalize_cache_query(&query);
        let cache_key = (source, norm_query.clone(), start, end);
        if let Some(cached) = self.cache.lock().ok().and_then(|mut c| c.get(&cache_key)) {
            if let Some(token) = cached.next_token.clone() {
                store_continuation(&self.continuations, source, &norm_query, end + 1, token);
            }
            self.loading.store(false, Ordering::SeqCst);
            self.has_more.store(cached.has_more, Ordering::SeqCst);
            if !cached.tracks.is_empty() || replace_first {
                on_event(SearchEvent::Tracks {
                    gen,
                    tracks: cached.tracks.clone(),
                    replace: replace_first,
                    has_more: cached.has_more,
                });
            }
            on_event(SearchEvent::Finished {
                gen,
                total: cached.tracks.len(),
                has_more: cached.has_more,
            });
            return;
        }

        self.loading.store(true, Ordering::SeqCst);
        self.has_more.store(false, Ordering::SeqCst);

        let gen_ref = Arc::clone(&self.gen);
        let loading_ref = Arc::clone(&self.loading);
        let has_more_ref = Arc::clone(&self.has_more);
        let child_ref = Arc::clone(&self.active_child);
        let cache_ref = Arc::clone(&self.cache);
        let continuations_ref = Arc::clone(&self.continuations);
        let http_agent_ref = Arc::clone(&self.http_agent);
        let source_str = source.as_str().to_string();

        thread::spawn(move || {
            if source == SourceMode::YouTube && !is_http_url(&query) {
                let agent = get_or_init_search_agent(&http_agent_ref);
                match try_direct_youtube_search(
                    agent,
                    &query,
                    &norm_query,
                    start,
                    gen,
                    &gen_ref,
                    &continuations_ref,
                ) {
                    DirectSearchOutcome::Stale => return,
                    DirectSearchOutcome::Fallback => {}
                    DirectSearchOutcome::Success { tracks, next_token } => {
                        if gen_ref.load(Ordering::SeqCst) != gen {
                            crate::types::trim_allocator();
                            return;
                        }
                        let has_more = next_token.is_some();
                        if let Some(ref token) = next_token {
                            store_continuation(
                                &continuations_ref,
                                source,
                                &norm_query,
                                end + 1,
                                token.clone(),
                            );
                        }
                        let total = tracks.len();

                        on_event(SearchEvent::Tracks {
                            gen,
                            tracks: tracks.clone(),
                            replace: replace_first,
                            has_more,
                        });

                        if let Ok(mut cache) = cache_ref.lock() {
                            cache.insert(
                                cache_key.clone(),
                                CachedPage {
                                    tracks,
                                    has_more,
                                    next_token,
                                },
                            );
                        }

                        loading_ref.store(false, Ordering::SeqCst);
                        has_more_ref.store(has_more, Ordering::SeqCst);
                        on_event(SearchEvent::Finished {
                            gen,
                            total,
                            has_more,
                        });
                        return;
                    }
                }
            } else if source == SourceMode::SoundCloud && !is_http_url(&query) {
                let agent = get_or_init_search_agent(&http_agent_ref);
                let offset = start.saturating_sub(1);
                let next_href_hint = if start > 1 {
                    lookup_continuation(&continuations_ref, source, &norm_query, start)
                } else {
                    None
                };
                match try_direct_soundcloud_search(
                    agent,
                    &query,
                    offset,
                    next_href_hint.as_deref(),
                    gen,
                    &gen_ref,
                ) {
                    SoundCloudSearchOutcome::Stale => return,
                    SoundCloudSearchOutcome::Fallback => {}
                    SoundCloudSearchOutcome::Success { tracks, next_href } => {
                        if gen_ref.load(Ordering::SeqCst) != gen {
                            crate::types::trim_allocator();
                            return;
                        }
                        let has_more = next_href.is_some();
                        if let Some(ref href) = next_href {
                            store_continuation(
                                &continuations_ref,
                                source,
                                &norm_query,
                                end + 1,
                                href.clone(),
                            );
                        }
                        let total = tracks.len();

                        on_event(SearchEvent::Tracks {
                            gen,
                            tracks: tracks.clone(),
                            replace: replace_first,
                            has_more,
                        });

                        if let Ok(mut cache) = cache_ref.lock() {
                            cache.insert(
                                cache_key.clone(),
                                CachedPage {
                                    tracks,
                                    has_more,
                                    next_token: next_href,
                                },
                            );
                        }

                        loading_ref.store(false, Ordering::SeqCst);
                        has_more_ref.store(has_more, Ordering::SeqCst);
                        on_event(SearchEvent::Finished {
                            gen,
                            total,
                            has_more,
                        });
                        return;
                    }
                }
            }

            let tracks = match run_yt_dlp_stage(
                gen,
                &query,
                source,
                &source_str,
                start,
                end,
                replace_first,
                &gen_ref,
                &child_ref,
                &on_event,
            ) {
                Ok(tracks) => tracks,
                Err(Some(err)) => {
                    loading_ref.store(false, Ordering::SeqCst);
                    if gen_ref.load(Ordering::SeqCst) == gen {
                        on_event(SearchEvent::Failed { gen, error: err });
                    }
                    return;
                }
                Err(None) => {
                    loading_ref.store(false, Ordering::SeqCst);
                    return;
                }
            };

            if gen_ref.load(Ordering::SeqCst) != gen {
                return;
            }

            loading_ref.store(false, Ordering::SeqCst);
            let total = tracks.len();
            let has_more = total >= PAGE_SIZE;
            has_more_ref.store(has_more, Ordering::SeqCst);

            if let Ok(mut cache) = cache_ref.lock() {
                cache.insert(
                    cache_key,
                    CachedPage {
                        tracks,
                        has_more,
                        next_token: None,
                    },
                );
            }

            on_event(SearchEvent::Finished {
                gen,
                total,
                has_more,
            });
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn run_yt_dlp_stage(
    gen: u64,
    query: &str,
    source: SourceMode,
    source_str: &str,
    start: usize,
    end: usize,
    replace_first: bool,
    gen_ref: &Arc<AtomicU64>,
    child_ref: &Arc<Mutex<Option<Child>>>,
    on_event: &Arc<dyn Fn(SearchEvent) + Send + Sync>,
) -> Result<Vec<Track>, Option<String>> {
    let primary_target = build_search_target(query, source, end);
    let tracks = run_yt_dlp_target(
        gen,
        &primary_target,
        source,
        source_str,
        start,
        end,
        replace_first,
        gen_ref,
        child_ref,
        on_event,
    )?;

    if !tracks.is_empty() || source != SourceMode::YouTube || is_http_url(query) {
        return Ok(tracks);
    }

    let normalized = normalize_youtube_fallback_query(query);
    if !normalized.is_empty() && normalized != query.trim() {
        if gen_ref.load(Ordering::SeqCst) != gen {
            return Err(None);
        }
        let fallback_target = format!("ytsearch{end}:{normalized}");
        let tracks = run_yt_dlp_target(
            gen,
            &fallback_target,
            source,
            source_str,
            start,
            end,
            replace_first,
            gen_ref,
            child_ref,
            on_event,
        )?;
        if !tracks.is_empty() {
            return Ok(tracks);
        }
    }

    if gen_ref.load(Ordering::SeqCst) != gen {
        return Err(None);
    }
    let music_target = build_youtube_music_search_url(query);
    run_yt_dlp_target(
        gen,
        &music_target,
        source,
        source_str,
        start,
        end,
        replace_first,
        gen_ref,
        child_ref,
        on_event,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_yt_dlp_target(
    gen: u64,
    target: &str,
    source: SourceMode,
    source_str: &str,
    start: usize,
    end: usize,
    replace_first: bool,
    gen_ref: &Arc<AtomicU64>,
    child_ref: &Arc<Mutex<Option<Child>>>,
    on_event: &Arc<dyn Fn(SearchEvent) + Send + Sync>,
) -> Result<Vec<Track>, Option<String>> {
    if gen_ref.load(Ordering::SeqCst) != gen {
        return Err(None);
    }

    let start_s = start.to_string();
    let end_s = end.to_string();

    let mut cmd = Command::new("yt-dlp");
    hide_window(&mut cmd);
    cmd.env("PYTHONUNBUFFERED", "1").args([
        "--no-config",
        "--lazy-playlist",
        "--flat-playlist",
        "-j",
        "--no-warnings",
        "--ignore-errors",
        "--skip-download",
        "--no-check-formats",
        "--socket-timeout",
        "10",
    ]);
    if source == SourceMode::YouTube {
        cmd.args(["--extractor-args", "youtube:skip=dash,hls,translated_subs"]);
    }
    cmd.args([
        "--playlist-start",
        &start_s,
        "--playlist-end",
        &end_s,
        target,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| Some(format!("Failed to start yt-dlp: {e}")))?;

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Some("yt-dlp stdout pipe unavailable".to_string()));
    };
    let stderr = child.stderr.take();

    if let Ok(mut guard) = child_ref.lock() {
        if gen_ref.load(Ordering::SeqCst) != gen {
            let _ = child.kill();
            let _ = child.wait();
            return Err(None);
        }
        if let Some(mut old) = guard.take() {
            let _ = old.kill();
            let _ = old.wait();
        }
        *guard = Some(child);
    } else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Some("yt-dlp process lock unavailable".to_string()));
    }

    let (tx, rx) = mpsc::channel::<Track>();
    let gen_reader = Arc::clone(gen_ref);
    let src_owned = source_str.to_string();
    let reader_handle = thread::Builder::new()
        .name("fp-ytdlp-stdout".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if gen_reader.load(Ordering::SeqCst) != gen {
                    break;
                }
                let Ok(line) = line else { break };
                if let Some(track) = parse_track_json(&line, &src_owned) {
                    if tx.send(track).is_err() {
                        break;
                    }
                }
            }
        })
        .map_err(|e| Some(format!("Failed to start yt-dlp reader: {e}")))?;
    let stderr_handle = thread::Builder::new()
        .name("fp-ytdlp-stderr".into())
        .stack_size(128 * 1024)
        .spawn(move || match stderr {
            Some(pipe) => {
                crate::audio_ffmpeg::read_capped_and_drain(pipe, STDERR_CAP).unwrap_or_default()
            }
            None => Vec::new(),
        })
        .ok();

    let mut all_tracks = Vec::new();
    let mut sent_count = 0usize;
    let mut batch = Vec::new();
    let mut batch_started = Instant::now();
    let batch_window = Duration::from_millis(BATCH_FLUSH_MS);

    loop {
        if gen_ref.load(Ordering::SeqCst) != gen {
            break;
        }

        let recv_res = if batch.is_empty() {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        } else {
            let rem = batch_window.saturating_sub(batch_started.elapsed());
            rx.recv_timeout(rem)
        };

        match recv_res {
            Ok(track) => {
                if gen_ref.load(Ordering::SeqCst) != gen {
                    break;
                }
                all_tracks.push(track.clone());
                if sent_count < STREAM_FIRST_INDIVIDUAL {
                    let replace = replace_first && sent_count == 0;
                    sent_count += 1;
                    on_event(SearchEvent::Tracks {
                        gen,
                        tracks: vec![track],
                        replace,
                        has_more: false,
                    });
                } else {
                    if batch.is_empty() {
                        batch_started = Instant::now();
                    }
                    batch.push(track);
                    if batch.len() >= BATCH_MAX_TRACKS || batch_started.elapsed() >= batch_window {
                        let out = std::mem::take(&mut batch);
                        sent_count += out.len();
                        on_event(SearchEvent::Tracks {
                            gen,
                            tracks: out,
                            replace: false,
                            has_more: false,
                        });
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !batch.is_empty() && gen_ref.load(Ordering::SeqCst) == gen {
                    let out = std::mem::take(&mut batch);
                    sent_count += out.len();
                    on_event(SearchEvent::Tracks {
                        gen,
                        tracks: out,
                        replace: false,
                        has_more: false,
                    });
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if !batch.is_empty() && gen_ref.load(Ordering::SeqCst) == gen {
                    let out = std::mem::take(&mut batch);
                    on_event(SearchEvent::Tracks {
                        gen,
                        tracks: out,
                        replace: false,
                        has_more: false,
                    });
                }
                break;
            }
        }
    }

    drop(rx);
    let _ = reader_handle.join();

    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes);

    let exit_status = child_ref
        .lock()
        .ok()
        .and_then(|mut g| g.take())
        .and_then(|mut c| c.wait().ok());

    crate::types::trim_allocator();

    if gen_ref.load(Ordering::SeqCst) != gen {
        return Err(None);
    }

    if all_tracks.is_empty() {
        if let Some(status) = exit_status {
            if !status.success() {
                return Err(Some(format_yt_dlp_error(status.code(), &stderr_text)));
            }
        }
    }

    Ok(all_tracks)
}

fn kill_child(slot: &Arc<Mutex<Option<Child>>>) {
    if let Ok(mut guard) = slot.lock() {
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn is_http_url(query: &str) -> bool {
    let trimmed = query.trim();
    trimmed
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
}

fn build_search_target(query: &str, source: SourceMode, end: usize) -> String {
    if is_http_url(query) {
        query.trim().to_string()
    } else if source == SourceMode::SoundCloud {
        format!("scsearch{end}:{query}")
    } else {
        format!("ytsearch{end}:{query}")
    }
}

fn normalize_youtube_fallback_query(query: &str) -> String {
    let mut cleaned = String::with_capacity(query.len());
    for ch in query.chars() {
        match ch {
            '\'' | '\u{2019}' | '\u{2018}' | '`' => {}
            '/' | '\\' | '(' | ')' | '[' | ']' | '{' | '}' | '#' | '"' | ',' | ';' | ':' | '|' => {
                cleaned.push(' ')
            }
            _ => cleaned.push(ch),
        }
    }
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn percent_encode_query(query: &str) -> String {
    let trimmed = query.trim();
    let mut out = String::with_capacity(trimmed.len());
    for byte in trimmed.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            b' ' => out.push_str("%20"),
            b => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

fn build_youtube_music_search_url(query: &str) -> String {
    format!(
        "https://music.youtube.com/search?q={}",
        percent_encode_query(query)
    )
}

enum DirectSearchOutcome {
    Success {
        tracks: Vec<Track>,
        next_token: Option<String>,
    },
    Fallback,
    Stale,
}

enum HttpSearchOutcome {
    Success {
        tracks: Vec<Track>,
        next_token: Option<String>,
    },
    Failed,
    Stale,
}

fn get_or_init_search_agent(agent_lock: &std::sync::OnceLock<ureq::Agent>) -> &ureq::Agent {
    agent_lock.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(4))
            .timeout_read(Duration::from_secs(5))
            .timeout(Duration::from_secs(5))
            .build()
    })
}

fn non_empty_opt(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn normalize_youtube_channel_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_http_url(trimmed) {
        Some(trimmed.to_string())
    } else if trimmed.starts_with('/') {
        Some(format!("https://www.youtube.com{trimmed}"))
    } else {
        None
    }
}

fn extract_youtube_channel_meta(video: &Value) -> (Option<String>, Option<String>) {
    let mut channel_id = None;
    let mut channel_url = None;

    for key in ["ownerText", "longBylineText", "shortBylineText"] {
        let Some(field) = video.get(key) else {
            continue;
        };
        let mut endpoints = Vec::new();
        if let Some(runs) = field.get("runs").and_then(Value::as_array) {
            for run in runs {
                if let Some(ep) = run.get("navigationEndpoint") {
                    endpoints.push(ep);
                }
            }
        }
        if let Some(ep) = field.get("navigationEndpoint") {
            endpoints.push(ep);
        }
        for ep in endpoints {
            if channel_id.is_none() {
                channel_id = ep
                    .pointer("/browseEndpoint/browseId")
                    .and_then(Value::as_str)
                    .and_then(non_empty_opt);
            }
            if channel_url.is_none() {
                channel_url = ep
                    .pointer("/browseEndpoint/canonicalBaseUrl")
                    .and_then(Value::as_str)
                    .and_then(normalize_youtube_channel_url)
                    .or_else(|| {
                        ep.pointer("/commandMetadata/webCommandMetadata/url")
                            .and_then(Value::as_str)
                            .and_then(normalize_youtube_channel_url)
                    });
            }
            if channel_id.is_some() && channel_url.is_some() {
                return (channel_id, channel_url);
            }
        }
    }

    if channel_url.is_none() {
        if let Some(cid) = channel_id.as_deref() {
            channel_url = Some(format!("https://www.youtube.com/channel/{cid}"));
        }
    }
    (channel_id, channel_url)
}

fn innertube_browse_body(browse_id: &str, params: Option<&str>) -> String {
    let mut body = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": INNERTUBE_CLIENT_VERSION,
                "hl": "en",
                "gl": "US"
            }
        },
        "browseId": browse_id
    });
    if let Some(p) = params {
        body["params"] = Value::String(p.to_string());
    }
    body.to_string()
}

fn innertube_query_body(query: &str) -> String {
    serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": INNERTUBE_CLIENT_VERSION,
                "hl": "en",
                "gl": "US"
            }
        },
        "query": query,
        "params": YOUTUBE_SEARCH_PARAMS
    })
    .to_string()
}

fn innertube_continuation_body(token: &str) -> String {
    serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": INNERTUBE_CLIENT_VERSION,
                "hl": "en",
                "gl": "US"
            }
        },
        "continuation": token
    })
    .to_string()
}

fn read_prefix_from_reader(reader: impl Read, max_bytes: u64) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    reader.take(max_bytes).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn read_response_prefix(response: ureq::Response, max_bytes: u64) -> Option<Vec<u8>> {
    read_prefix_from_reader(response.into_reader(), max_bytes)
}

fn read_bounded_response_limit(response: ureq::Response, max_bytes: u64) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    response
        .into_reader()
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > max_bytes {
        return None;
    }
    Some(buf)
}

fn read_bounded_response(response: ureq::Response) -> Option<Vec<u8>> {
    read_bounded_response_limit(response, MAX_INNERTUBE_BYTES)
}

fn fetch_innertube_page(
    agent: &ureq::Agent,
    body: &str,
    gen: u64,
    gen_ref: &Arc<AtomicU64>,
) -> HttpSearchOutcome {
    if gen_ref.load(Ordering::SeqCst) != gen {
        crate::types::trim_allocator();
        return HttpSearchOutcome::Stale;
    }

    let response = match agent
        .post(INNERTUBE_SEARCH_URL)
        .set("Content-Type", "application/json")
        .set("User-Agent", YOUTUBE_USER_AGENT)
        .set("Origin", "https://www.youtube.com")
        .set("Referer", "https://www.youtube.com/")
        .send_string(body)
    {
        Ok(response) => response,
        Err(_) => return HttpSearchOutcome::Failed,
    };

    if gen_ref.load(Ordering::SeqCst) != gen {
        crate::types::trim_allocator();
        return HttpSearchOutcome::Stale;
    }

    let buf = match read_bounded_response(response) {
        Some(buf) => buf,
        None => return HttpSearchOutcome::Failed,
    };

    if gen_ref.load(Ordering::SeqCst) != gen {
        drop(buf);
        crate::types::trim_allocator();
        return HttpSearchOutcome::Stale;
    }

    let parsed = parse_innertube_search_json(&buf, PAGE_SIZE);
    drop(buf);
    crate::types::trim_allocator();

    match parsed {
        Some((tracks, next_token)) if !tracks.is_empty() => {
            HttpSearchOutcome::Success { tracks, next_token }
        }
        _ => HttpSearchOutcome::Failed,
    }
}

fn fetch_html_search_page(
    agent: &ureq::Agent,
    query: &str,
    gen: u64,
    gen_ref: &Arc<AtomicU64>,
) -> HttpSearchOutcome {
    if gen_ref.load(Ordering::SeqCst) != gen {
        crate::types::trim_allocator();
        return HttpSearchOutcome::Stale;
    }

    let url = format!(
        "https://www.youtube.com/results?search_query={}&sp=EgIQAQ%253D%253D",
        percent_encode_query(query)
    );
    let response = match agent
        .get(&url)
        .set("User-Agent", YOUTUBE_USER_AGENT)
        .set("Origin", "https://www.youtube.com")
        .set("Referer", "https://www.youtube.com/")
        .call()
    {
        Ok(response) => response,
        Err(_) => return HttpSearchOutcome::Failed,
    };

    if gen_ref.load(Ordering::SeqCst) != gen {
        crate::types::trim_allocator();
        return HttpSearchOutcome::Stale;
    }

    let buf = match read_bounded_response(response) {
        Some(buf) => buf,
        None => return HttpSearchOutcome::Failed,
    };

    if gen_ref.load(Ordering::SeqCst) != gen {
        drop(buf);
        crate::types::trim_allocator();
        return HttpSearchOutcome::Stale;
    }

    let parsed = extract_yt_initial_data_json_bytes(&buf)
        .and_then(|json| parse_innertube_search_json(json, PAGE_SIZE));
    drop(buf);
    crate::types::trim_allocator();

    match parsed {
        Some((tracks, next_token)) if !tracks.is_empty() => {
            HttpSearchOutcome::Success { tracks, next_token }
        }
        _ => HttpSearchOutcome::Failed,
    }
}

fn lookup_continuation(
    continuations: &ContinuationStore,
    source: SourceMode,
    norm_query: &str,
    start: usize,
) -> Option<String> {
    let guard = continuations.lock().ok()?;
    guard
        .iter()
        .find(|(src, query, page_start, _)| {
            *src == source && query == norm_query && *page_start == start
        })
        .map(|(_, _, _, token)| token.clone())
}

fn store_continuation(
    continuations: &ContinuationStore,
    source: SourceMode,
    norm_query: &str,
    start: usize,
    token: String,
) {
    if token.is_empty() {
        return;
    }
    if let Ok(mut guard) = continuations.lock() {
        guard.retain(|(src, query, page_start, _)| {
            !(*src == source && query == norm_query && *page_start == start)
        });
        while guard.len() >= MAX_CACHED_PAGES {
            guard.remove(0);
        }
        guard.push((source, norm_query.to_string(), start, token));
    }
}

fn try_direct_youtube_search(
    agent: &ureq::Agent,
    query: &str,
    norm_query: &str,
    start: usize,
    gen: u64,
    gen_ref: &Arc<AtomicU64>,
    continuations: &ContinuationStore,
) -> DirectSearchOutcome {
    if start == 1 {
        let body = innertube_query_body(query);
        match fetch_innertube_page(agent, &body, gen, gen_ref) {
            HttpSearchOutcome::Success { tracks, next_token } => {
                return DirectSearchOutcome::Success { tracks, next_token };
            }
            HttpSearchOutcome::Stale => return DirectSearchOutcome::Stale,
            HttpSearchOutcome::Failed => {}
        }

        match fetch_html_search_page(agent, query, gen, gen_ref) {
            HttpSearchOutcome::Success { tracks, next_token } => {
                DirectSearchOutcome::Success { tracks, next_token }
            }
            HttpSearchOutcome::Stale => DirectSearchOutcome::Stale,
            HttpSearchOutcome::Failed => DirectSearchOutcome::Fallback,
        }
    } else {
        let Some(token) =
            lookup_continuation(continuations, SourceMode::YouTube, norm_query, start)
        else {
            return DirectSearchOutcome::Fallback;
        };
        let body = innertube_continuation_body(&token);
        match fetch_innertube_page(agent, &body, gen, gen_ref) {
            HttpSearchOutcome::Success { tracks, next_token } => {
                DirectSearchOutcome::Success { tracks, next_token }
            }
            HttpSearchOutcome::Stale => DirectSearchOutcome::Stale,
            HttpSearchOutcome::Failed => DirectSearchOutcome::Fallback,
        }
    }
}

fn parse_duration_text(text: &str) -> i32 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let mut total: i64 = 0;
    for part in trimmed.split(':') {
        let part = part.trim();
        if part.is_empty() {
            return 0;
        }
        let Ok(value) = part.parse::<i64>() else {
            return 0;
        };
        if value < 0 {
            return 0;
        }
        total = total.saturating_mul(60).saturating_add(value);
    }
    total.min(i32::MAX as i64) as i32
}

fn text_content(value: &Value) -> Option<String> {
    if let Some(text) = value.get("simpleText").and_then(Value::as_str) {
        let text = text.trim();
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }

    let runs = value.get("runs").and_then(Value::as_array)?;
    let mut out = String::new();
    for run in runs {
        if let Some(text) = run.get("text").and_then(Value::as_str) {
            out.push_str(text);
        }
    }
    let out = out.trim();
    if out.is_empty() {
        None
    } else {
        Some(out.to_string())
    }
}

fn extract_continuation_item_token(item: &Value) -> Option<String> {
    let token = item
        .pointer("/continuationEndpoint/continuationCommand/token")
        .and_then(Value::as_str)?
        .trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

fn extract_section_list_token(section_list: &Value) -> Option<String> {
    let continuations = section_list
        .get("continuations")
        .and_then(Value::as_array)?;
    for continuation in continuations {
        for path in [
            "/nextContinuationData/continuation",
            "/continuationCommand/token",
            "/reloadContinuationData/continuation",
        ] {
            if let Some(token) = continuation.pointer(path).and_then(Value::as_str) {
                let token = token.trim();
                if !token.is_empty() {
                    return Some(token.to_string());
                }
            }
        }
    }
    None
}

struct InnertubePage {
    tracks: Vec<Track>,
    seen: HashSet<String>,
    max_tracks: usize,
    next_token: Option<String>,
}

impl InnertubePage {
    fn new(max_tracks: usize) -> Self {
        Self {
            tracks: Vec::new(),
            seen: HashSet::new(),
            max_tracks,
            next_token: None,
        }
    }

    fn collect_items(&mut self, items: &[Value]) {
        for item in items {
            if let Some(video) = item.get("videoRenderer") {
                self.push_video(video);
            } else if let Some(continuation) = item.get("continuationItemRenderer") {
                if self.next_token.is_none() {
                    self.next_token = extract_continuation_item_token(continuation);
                }
            } else if let Some(contents) = item
                .pointer("/itemSectionRenderer/contents")
                .and_then(Value::as_array)
            {
                self.collect_items(contents);
            }
        }
    }

    fn push_video(&mut self, video: &Value) {
        if self.tracks.len() >= self.max_tracks || video.get("upcomingEventData").is_some() {
            return;
        }
        let Some(video_id) = video.get("videoId").and_then(Value::as_str).map(str::trim) else {
            return;
        };
        if !is_youtube_video_id(video_id) {
            return;
        }
        let Some(title) = video.get("title").and_then(text_content) else {
            return;
        };
        let video_id = video_id.to_string();
        if !self.seen.insert(video_id.clone()) {
            return;
        }

        let artist = ["ownerText", "longBylineText", "shortBylineText"]
            .iter()
            .find_map(|key| video.get(*key).and_then(text_content))
            .unwrap_or_default();
        let (channel_id, channel_url) = extract_youtube_channel_meta(video);
        let duration = video
            .get("lengthText")
            .and_then(text_content)
            .or_else(|| {
                video
                    .get("thumbnailOverlays")
                    .and_then(Value::as_array)
                    .and_then(|overlays| {
                        overlays.iter().find_map(|ov| {
                            ov.pointer("/thumbnailOverlayTimeStatusRenderer/text")
                                .and_then(text_content)
                        })
                    })
            })
            .map(|text| parse_duration_text(&text))
            .unwrap_or(0);

        self.tracks.push(Track {
            url: format!("https://www.youtube.com/watch?v={video_id}"),
            art_url: format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"),
            id: video_id,
            title,
            artist,
            duration,
            source: SourceMode::YouTube.as_str().to_string(),
            channel_id,
            channel_url,
        });
    }

    fn push_lockup(&mut self, lockup: &Value) {
        if self.tracks.len() >= self.max_tracks {
            return;
        }
        if let Some(content_type) = lockup.get("contentType").and_then(Value::as_str) {
            if content_type != "LOCKUP_CONTENT_TYPE_VIDEO" {
                return;
            }
        }
        let Some(video_id) = lockup
            .get("contentId")
            .and_then(Value::as_str)
            .or_else(|| {
                lockup
                    .pointer("/rendererContext/commandContext/onTap/innertubeCommand/watchEndpoint/videoId")
                    .and_then(Value::as_str)
            })
            .map(str::trim)
        else {
            return;
        };
        if !is_youtube_video_id(video_id) {
            return;
        }
        let Some(title) = lockup
            .pointer("/metadata/lockupMetadataViewModel/title/content")
            .and_then(Value::as_str)
            .and_then(non_empty_opt)
            .or_else(|| {
                lockup
                    .pointer("/metadata/lockupMetadataViewModel/title")
                    .and_then(text_content)
            })
        else {
            return;
        };
        let video_id = video_id.to_string();
        if !self.seen.insert(video_id.clone()) {
            return;
        }
        let art_url = lockup
            .pointer("/contentImage/thumbnailViewModel/image/sources")
            .and_then(Value::as_array)
            .and_then(|sources| {
                sources
                    .iter()
                    .filter_map(|s| {
                        let url = s.get("url").and_then(Value::as_str).map(str::trim)?;
                        if !is_http_url(url) {
                            return None;
                        }
                        let w = s.get("width").and_then(Value::as_u64).unwrap_or(0);
                        let h = s.get("height").and_then(Value::as_u64).unwrap_or(0);
                        Some((w.saturating_mul(h), url.to_string()))
                    })
                    .max_by_key(|(area, _)| *area)
                    .map(|(_, url)| url)
            })
            .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));
        let duration = lockup
            .pointer("/contentImage/thumbnailViewModel/overlays")
            .or_else(|| lockup.get("overlays"))
            .and_then(Value::as_array)
            .and_then(|overlays| {
                overlays.iter().find_map(|ov| {
                    ov.pointer("/thumbnailBottomOverlayViewModel/badges")
                        .and_then(Value::as_array)
                        .and_then(|badges| {
                            badges.iter().find_map(|b| {
                                b.pointer("/thumbnailBadgeViewModel/text")
                                    .and_then(Value::as_str)
                                    .map(parse_duration_text)
                                    .filter(|&d| d > 0)
                            })
                        })
                })
            })
            .unwrap_or(0);

        self.tracks.push(Track {
            url: format!("https://www.youtube.com/watch?v={video_id}"),
            art_url,
            id: video_id,
            title,
            artist: String::new(),
            duration,
            source: SourceMode::YouTube.as_str().to_string(),
            channel_id: None,
            channel_url: None,
        });
    }
}

pub fn parse_innertube_next_tracks(
    bytes: &[u8],
    seed_video_id: &str,
    played_ids: &HashSet<String>,
    max_tracks: usize,
) -> Vec<Track> {
    fn walk(node: &Value, page: &mut InnertubePage, played: &HashSet<String>, depth: usize) {
        if depth > 32 || page.tracks.len() >= page.max_tracks {
            return;
        }
        match node {
            Value::Object(map) => {
                for (key, child) in map {
                    if page.tracks.len() >= page.max_tracks {
                        break;
                    }
                    let before = page.tracks.len();
                    match key.as_str() {
                        "playlistPanelVideoRenderer" | "compactVideoRenderer" => {
                            page.push_video(child);
                        }
                        "lockupViewModel" => {
                            if child.get("upcomingEventData").is_none() {
                                page.push_lockup(child);
                            }
                        }
                        _ => {
                            walk(child, page, played, depth + 1);
                            continue;
                        }
                    }
                    if let Some(track) = page.tracks.get_mut(before) {
                        if played.contains(&track.id) {
                            page.tracks.pop();
                            continue;
                        }
                        track.source.make_ascii_lowercase();
                        if key == "lockupViewModel" {
                            track.art_url =
                                format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", track.id);
                        }
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, page, played, depth + 1);
                    if page.tracks.len() >= page.max_tracks {
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    let Ok(root) = serde_json::from_slice::<Value>(bytes) else {
        return Vec::new();
    };
    let mut page = InnertubePage::new(max_tracks);
    page.seen.insert(seed_video_id.to_owned());
    walk(&root, &mut page, played_ids, 0);
    page.tracks
}

#[allow(dead_code)]
pub fn fetch_radio_tracks(
    video_id: &str,
    played_ids: &HashSet<String>,
) -> Result<Vec<Track>, String> {
    let result = (|| {
        if !is_youtube_video_id(video_id) {
            return Err("Invalid YouTube video ID".to_string());
        }
        let body = serde_json::json!({
            "context": {"client": {
                "clientName": "WEB", "clientVersion": INNERTUBE_CLIENT_VERSION,
                "hl": "en", "gl": "US"
            }},
            "videoId": video_id,
            "playlistId": format!("RD{video_id}")
        });
        let response = player_http_agent()
            .post(INNERTUBE_NEXT_URL)
            .set("Content-Type", "application/json")
            .set("User-Agent", YOUTUBE_USER_AGENT)
            .set("Origin", "https://www.youtube.com")
            .set("Referer", "https://www.youtube.com/")
            .send_string(&body.to_string())
            .map_err(|e| format!("YouTube radio request failed: {e}"))?;
        let buf = read_bounded_response(response)
            .ok_or_else(|| "Unreadable or oversized YouTube radio response".to_string())?;
        let tracks = parse_innertube_next_tracks(&buf, video_id, played_ids, PAGE_SIZE);
        drop(buf);
        Ok(tracks)
    })();
    crate::types::trim_allocator();
    result
}

fn collect_innertube_browse_videos(node: &Value, page: &mut InnertubePage, depth: usize) {
    if depth > 24 || page.tracks.len() >= page.max_tracks {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(v) = map
                .get("videoRenderer")
                .or_else(|| map.get("gridVideoRenderer"))
                .or_else(|| map.get("playlistVideoRenderer"))
            {
                page.push_video(v);
                return;
            }
            if let Some(lockup) = map.get("lockupViewModel") {
                page.push_lockup(lockup);
                return;
            }
            if let Some(rich) = map.get("richItemRenderer") {
                if let Some(content) = rich.get("content") {
                    if let Some(v) = content
                        .get("videoRenderer")
                        .or_else(|| content.get("gridVideoRenderer"))
                    {
                        page.push_video(v);
                        return;
                    }
                    if let Some(lockup) = content.get("lockupViewModel") {
                        page.push_lockup(lockup);
                        return;
                    }
                }
            }
            for key in [
                "contents",
                "tabs",
                "tabRenderer",
                "content",
                "richGridRenderer",
                "sectionListRenderer",
                "itemSectionRenderer",
                "gridRenderer",
                "shelfRenderer",
                "horizontalListRenderer",
                "playlistVideoListRenderer",
                "onResponseReceivedActions",
                "onResponseReceivedCommands",
                "appendContinuationItemsAction",
                "reloadContinuationItemsCommand",
                "continuationItems",
                "items",
                "twoColumnBrowseResultsRenderer",
                "singleColumnBrowseResultsRenderer",
            ] {
                if let Some(child) = map.get(key) {
                    collect_innertube_browse_videos(child, page, depth + 1);
                    if page.tracks.len() >= page.max_tracks {
                        return;
                    }
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_innertube_browse_videos(item, page, depth + 1);
                if page.tracks.len() >= page.max_tracks {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn parse_innertube_browse_json(
    bytes: &[u8],
    max_tracks: usize,
    fallback_artist: &str,
    fallback_channel_id: Option<&str>,
    fallback_channel_url: Option<&str>,
) -> Vec<Track> {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return Vec::new();
    };
    if !value.is_object() {
        return Vec::new();
    }
    let mut page = InnertubePage::new(max_tracks);
    collect_innertube_browse_videos(&value, &mut page, 0);
    let fallback_artist = fallback_artist.trim();
    for track in &mut page.tracks {
        if track.artist.is_empty() && !fallback_artist.is_empty() {
            track.artist = fallback_artist.to_string();
        }
        if track.channel_id.is_none() {
            track.channel_id = fallback_channel_id.and_then(non_empty_opt);
        }
        if track.channel_url.is_none() {
            track.channel_url = fallback_channel_url
                .and_then(non_empty_opt)
                .filter(|u| is_http_url(u))
                .or_else(|| {
                    track
                        .channel_id
                        .as_deref()
                        .map(|cid| format!("https://www.youtube.com/channel/{cid}"))
                });
        }
    }
    page.tracks
}

fn parse_innertube_search_value(
    value: &Value,
    max_tracks: usize,
) -> Option<(Vec<Track>, Option<String>)> {
    let mut page = InnertubePage::new(max_tracks);

    if let Some(section_list) = value
        .pointer("/contents/twoColumnSearchResultsRenderer/primaryContents/sectionListRenderer")
    {
        if let Some(contents) = section_list.get("contents").and_then(Value::as_array) {
            page.collect_items(contents);
        }
        if page.next_token.is_none() {
            page.next_token = extract_section_list_token(section_list);
        }
    }

    if let Some(commands) = value
        .get("onResponseReceivedCommands")
        .and_then(Value::as_array)
    {
        for command in commands {
            if let Some(items) = command
                .pointer("/appendContinuationItemsAction/continuationItems")
                .and_then(Value::as_array)
            {
                page.collect_items(items);
            }
        }
    }

    if page.tracks.is_empty() {
        None
    } else {
        Some((page.tracks, page.next_token))
    }
}

fn parse_innertube_search_json(
    bytes: &[u8],
    max_tracks: usize,
) -> Option<(Vec<Track>, Option<String>)> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    if !value.is_object() {
        return None;
    }
    parse_innertube_search_value(&value, max_tracks)
}

fn extract_yt_initial_data_json_bytes(html: &[u8]) -> Option<&[u8]> {
    const MARKER: &[u8] = b"ytInitialData";
    let marker_idx = html.windows(MARKER.len()).position(|w| w == MARKER)?;
    let after_marker = &html[marker_idx + MARKER.len()..];
    let brace_offset = after_marker.iter().position(|&b| b == b'{')?;
    let candidate = &html[marker_idx + MARKER.len() + brace_offset..];

    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &byte) in candidate.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }

        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&candidate[..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
fn extract_yt_initial_data_json(html: &str) -> Option<&str> {
    extract_yt_initial_data_json_bytes(html.as_bytes())
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
}

pub fn format_yt_dlp_error(code: Option<i32>, stderr: &str) -> String {
    let meaningful = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .rev()
        .find(|l| l.starts_with("ERROR:"))
        .or_else(|| stderr.lines().map(str::trim).rfind(|l| !l.is_empty()));

    match meaningful {
        Some(line) => {
            let cleaned = line.strip_prefix("ERROR:").map(str::trim).unwrap_or(line);
            if cleaned.is_empty() {
                fallback_exit_msg(code)
            } else {
                cleaned.to_string()
            }
        }
        None => fallback_exit_msg(code),
    }
}

fn fallback_exit_msg(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("yt-dlp exited with code {c}"),
        None => "yt-dlp failed".to_string(),
    }
}

pub(crate) fn parse_track_value(val: &Value, source_str: &str) -> Option<Track> {
    if !val.is_object() {
        return None;
    }
    if is_non_playable_entry(val, source_str) {
        return None;
    }

    let id = json_id(val);
    let title = first_non_empty_str(val, &["title", "track"])?;
    let artist = extract_artist(val);
    let url = extract_url(val, &id, source_str)?;
    if is_youtube_entry(val, source_str) && is_non_watch_youtube_url(&url) {
        return None;
    }

    let mut art_url = extract_thumbnail(val);
    if art_url.is_empty() && is_youtube_entry(val, source_str) && is_youtube_video_id(&id) {
        art_url = format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg");
    }

    let duration = val
        .get("duration")
        .and_then(|d| d.as_f64().or_else(|| d.as_i64().map(|n| n as f64)))
        .map(|d| d.round().max(0.0) as i32)
        .unwrap_or(0);

    let (channel_id, channel_url) = if is_youtube_entry(val, source_str) {
        let cid = first_non_empty_str(val, &["channel_id"]);
        let curl = first_non_empty_str(val, &["channel_url", "uploader_url"])
            .and_then(|u| normalize_youtube_channel_url(&u))
            .or_else(|| {
                cid.as_deref()
                    .map(|c| format!("https://www.youtube.com/channel/{c}"))
            });
        (cid, curl)
    } else if source_str.eq_ignore_ascii_case("SoundCloud") || is_soundcloud_url(&url) {
        let cid = val
            .pointer("/user/id")
            .and_then(json_value_id)
            .or_else(|| first_non_empty_str(val, &["uploader_id", "channel_id"]));
        let curl = val
            .pointer("/user/permalink_url")
            .and_then(Value::as_str)
            .and_then(non_empty_opt)
            .filter(|u| is_http_url(u))
            .or_else(|| {
                first_non_empty_str(val, &["uploader_url", "channel_url"])
                    .filter(|u| is_http_url(u))
            });
        (cid, curl)
    } else {
        (None, None)
    };

    Some(Track {
        id,
        title,
        artist,
        url,
        art_url,
        duration,
        source: source_str.to_string(),
        channel_id,
        channel_url,
    })
}

pub fn parse_track_json(line: &str, source_str: &str) -> Option<Track> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    parse_track_value(&val, source_str)
}

fn is_non_playable_entry(val: &Value, source_str: &str) -> bool {
    if let Some(ie_key) = val.get("ie_key").and_then(Value::as_str) {
        if ie_key.eq_ignore_ascii_case("YoutubeTab")
            || ie_key.eq_ignore_ascii_case("YoutubePlaylist")
            || ie_key.eq_ignore_ascii_case("YoutubeChannel")
        {
            return true;
        }
    }

    if let Some(entry_type) = val.get("_type").and_then(Value::as_str) {
        if entry_type.eq_ignore_ascii_case("playlist") {
            return true;
        }
        if entry_type.eq_ignore_ascii_case("multi_video") {
            let is_yt = is_youtube_entry(val, source_str);
            let has_explicit_playable_url =
                first_non_empty_str(val, &["webpage_url", "url", "original_url"])
                    .is_some_and(|u| is_http_url(&u) && (!is_yt || !is_non_watch_youtube_url(&u)));
            if !has_explicit_playable_url {
                return true;
            }
        }
    }

    false
}

fn is_non_watch_youtube_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    if lower.contains("watch?v=") || lower.contains("youtu.be/") {
        return false;
    }
    lower.contains("/browse/")
        || lower.contains("/channel/")
        || lower.contains("/playlist?")
        || lower.contains("/c/")
        || lower.contains("/user/")
        || lower.contains("/@")
}

fn is_youtube_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn extract_youtube_video_id(url: &str) -> Option<String> {
    let url = ureq::get(url.trim()).request_url().ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let path = url.path().trim_end_matches('/');
    let id = match url.host() {
        "youtu.be" => path.strip_prefix('/')?.to_string(),
        "youtube.com" | "www.youtube.com" | "music.youtube.com" | "m.youtube.com" => {
            if path == "/watch" {
                url.as_url()
                    .query_pairs()
                    .find(|(key, _)| key == "v")?
                    .1
                    .into_owned()
            } else {
                path.strip_prefix("/shorts/")
                    .or_else(|| path.strip_prefix("/embed/"))?
                    .to_string()
            }
        }
        _ => return None,
    };
    is_youtube_video_id(&id).then_some(id)
}

#[allow(dead_code)]
pub fn extract_youtube_video_id_from_track(track: &Track) -> Option<String> {
    if track.source.eq_ignore_ascii_case("youtube") && is_youtube_video_id(&track.id) {
        return Some(track.id.clone());
    }
    extract_youtube_video_id(&track.url)
}

fn json_value_id(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => non_empty_opt(s),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn json_id(val: &Value) -> String {
    val.get("id").and_then(json_value_id).unwrap_or_default()
}

fn first_non_empty_str(val: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = val.get(*key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn extract_artist(val: &Value) -> String {
    if let Some(s) = first_non_empty_str(val, &["artist"]) {
        return s;
    }
    if let Some(arr) = val.get("artists").and_then(Value::as_array) {
        let names: Vec<&str> = arr
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("name").and_then(Value::as_str))
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if !names.is_empty() {
            return names.join(", ");
        }
    }
    first_non_empty_str(val, &["uploader", "channel", "creator", "uploader_id"]).unwrap_or_default()
}

fn extract_url(val: &Value, id: &str, source_str: &str) -> Option<String> {
    if let Some(u) = first_non_empty_str(val, &["webpage_url"]) {
        return Some(u);
    }
    if let Some(u) = first_non_empty_str(val, &["url", "original_url"]) {
        if u.starts_with("http://") || u.starts_with("https://") {
            return Some(u);
        }
        if !id.is_empty() && is_youtube_entry(val, source_str) {
            return Some(format!("https://www.youtube.com/watch?v={id}"));
        }
        return Some(u);
    }
    if !id.is_empty() && is_youtube_entry(val, source_str) {
        return Some(format!("https://www.youtube.com/watch?v={id}"));
    }
    None
}

fn is_youtube_entry(val: &Value, source_str: &str) -> bool {
    source_str.eq_ignore_ascii_case("YouTube")
        || val
            .get("ie_key")
            .and_then(Value::as_str)
            .map(|k| k.eq_ignore_ascii_case("Youtube"))
            .unwrap_or(false)
}

fn extract_thumbnail(val: &Value) -> String {
    if let Some(u) = first_non_empty_str(val, &["thumbnail"]) {
        return u;
    }
    let Some(arr) = val.get("thumbnails").and_then(Value::as_array) else {
        return String::new();
    };
    let mut best_url = None;
    let mut best_area = 0u64;
    for thumb in arr {
        let Some(u) = thumb.get("url").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if u.is_empty() {
            continue;
        }
        let w = thumb.get("width").and_then(Value::as_u64).unwrap_or(0);
        let h = thumb.get("height").and_then(Value::as_u64).unwrap_or(0);
        let area = w.saturating_mul(h);
        if best_url.is_none() || area >= best_area {
            best_area = area;
            best_url = Some(u.to_string());
        }
    }
    best_url.unwrap_or_default()
}

fn stream_header_value(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && !value.eq_ignore_ascii_case("NA") && !value.eq_ignore_ascii_case("None"))
        .then(|| value.to_string())
}

fn url_query_param<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    let query = url.split_once('?')?.1.split('#').next().unwrap_or("");
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        k.eq_ignore_ascii_case(name).then_some(v)
    })
}

/// Infers an FFmpeg demuxer name (`-f <fmt>`) from a MIME type/extension hint or URL.
/// Never forces a container format for HLS/DASH manifests.
pub fn infer_container_fmt(mime_or_ext: &str, url: &str) -> Option<String> {
    let hint = mime_or_ext.trim().to_ascii_lowercase();
    let url_l = url.trim().to_ascii_lowercase();
    if hint.contains("mpegurl")
        || hint.contains("m3u8")
        || hint.contains("mpd")
        || hint.contains("dash+xml")
        || hint.contains("vnd.apple")
        || hint == "hls"
        || hint == "dash"
        || url_l.contains(".m3u8")
        || url_l.contains(".mpd")
        || url_l.contains("mpegurl")
    {
        return None;
    }
    if hint.contains("audio/webm") || hint == "webm" || hint == "mkv" || hint == "matroska" {
        return Some("matroska".into());
    }
    if hint.contains("audio/mp4") || hint.contains("mp4a") || hint == "mp4" || hint == "m4a" {
        return Some("mp4".into());
    }
    if hint.contains("audio/mpeg") || hint == "mp3" {
        return Some("mp3".into());
    }
    if hint.contains("audio/ogg")
        || hint == "ogg"
        || hint == "oga"
        || hint == "opus"
        || hint.contains("opus")
    {
        return Some("ogg".into());
    }
    if let Some(itag) = url_query_param(&url_l, "itag") {
        match itag {
            "251" | "250" | "249" => return Some("matroska".into()),
            "140" | "139" | "141" => return Some("mp4".into()),
            _ => {}
        }
    }
    let path = url_l
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("");
    if path.ends_with(".webm") || path.ends_with(".mkv") {
        Some("matroska".into())
    } else if path.ends_with(".m4a") || path.ends_with(".mp4") {
        Some("mp4".into())
    } else if path.ends_with(".mp3") {
        Some("mp3".into())
    } else if path.ends_with(".ogg") || path.ends_with(".oga") || path.ends_with(".opus") {
        Some("ogg".into())
    } else {
        None
    }
}

fn player_http_agent() -> &'static ureq::Agent {
    PLAYER_HTTP_AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(2))
            .timeout_read(Duration::from_secs(2))
            .timeout(Duration::from_secs(3))
            .build()
    })
}

const YT_CLIENTS: usize = 4;
const VISION_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";

// Keep anonymous watch-page context local to this one player request.
fn watch_visitor(html: &str) -> Option<String> {
    let (_, value) = html.split_once(r#""VISITOR_DATA":"#)?;
    let visitor = serde_json::Deserializer::from_str(value)
        .into_iter::<String>()
        .next()?
        .ok()?;
    (!visitor.is_empty() && visitor.len() <= 1024 && visitor.bytes().all(|b| b.is_ascii_graphic()))
        .then_some(visitor)
}

fn player_body(context: &Value, video_id: &str) -> String {
    serde_json::json!({
        "context": context, "videoId": video_id,
        "contentCheckOk": true, "racyCheckOk": true
    })
    .to_string()
}

fn youtube_innertube_clients() -> [(Value, &'static str); YT_CLIENTS] {
    [
        (
            serde_json::json!({
                "client": {
                    "clientName": "ANDROID_VR", "clientVersion": "1.60.19",
                    "deviceMake": "Oculus", "deviceModel": "Quest 3", "androidSdkVersion": 32,
                    "osName": "Android", "osVersion": "12L", "hl": "en", "gl": "US"
                }
            }),
            "com.google.android.apps.youtube.vr.oculus/1.60.19 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
        ),
        (
            serde_json::json!({
                "client": {
                    "clientName": "IOS", "clientVersion": "20.10.4",
                    "deviceMake": "Apple", "deviceModel": "iPhone16,2",
                    "osName": "iPhone", "osVersion": "18.3.2.22D82", "hl": "en", "gl": "US"
                }
            }),
            "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        ),
        (
            serde_json::json!({
                "client": {
                    "clientName": "VISIONOS", "clientVersion": "1.02",
                    "deviceMake": "Apple", "deviceModel": "RealityDevice17,1",
                    "osName": "visionOS", "osVersion": "26.5.23O471",
                    "userAgent": VISION_USER_AGENT, "hl": "en", "gl": "US"
                }
            }),
            VISION_USER_AGENT,
        ),
        (
            serde_json::json!({
                "client": {
                    "clientName": "WEB_EMBEDDED_PLAYER", "clientVersion": "1.20240723.01.00",
                    "clientScreen": "EMBED", "hl": "en", "gl": "US"
                },
                "thirdParty": { "embedUrl": "https://www.youtube.com/" }
            }),
            YOUTUBE_USER_AGENT,
        ),
    ]
}

fn is_soundcloud_url(url: &str) -> bool {
    let Ok(parsed) = ureq::get(url.trim()).request_url() else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    matches!(
        parsed.host().to_ascii_lowercase().as_str(),
        "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com"
    )
}

pub fn is_soundcloud_track_url(url: &str) -> bool {
    let Ok(parsed) = ureq::get(url.trim()).request_url() else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let host = parsed.host().to_ascii_lowercase();
    if !matches!(
        host.as_str(),
        "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com"
    ) {
        return false;
    }
    let parts: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() != 2 {
        return false;
    }
    let user = parts[0].to_ascii_lowercase();
    let track = parts[1].to_ascii_lowercase();
    const RESERVED_USERS: &[&str] = &[
        "discover",
        "search",
        "stream",
        "you",
        "library",
        "pages",
        "terms-of-use",
        "privacy",
        "settings",
        "messages",
        "notifications",
        "upload",
        "pro",
        "go",
        "stations",
        "charts",
        "tags",
        "popular",
        "people",
    ];
    const RESERVED_SEGMENTS: &[&str] = &[
        "sets",
        "likes",
        "reposts",
        "tracks",
        "albums",
        "playlists",
        "followers",
        "following",
        "comments",
        "spotlight",
        "popular-tracks",
    ];
    !RESERVED_USERS.contains(&user.as_str()) && !RESERVED_SEGMENTS.contains(&track.as_str())
}

pub fn extract_soundcloud_script_urls(html: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut rest = html;
    while let Some(pos) = rest.find("<script") {
        let after = &rest[pos + 7..];
        let Some(tag_end) = after.find('>') else {
            break;
        };
        let tag = &after[..tag_end];
        rest = &after[tag_end + 1..];
        let Some(src_pos) = tag.find("src=") else {
            continue;
        };
        let val = tag[src_pos + 4..].trim_start();
        let (quote, after_q) = if let Some(s) = val.strip_prefix('"') {
            ('"', s)
        } else if let Some(s) = val.strip_prefix('\'') {
            ('\'', s)
        } else {
            continue;
        };
        let Some(end_q) = after_q.find(quote) else {
            continue;
        };
        let candidate = after_q[..end_q].trim();
        let base = candidate
            .split('?')
            .next()
            .unwrap_or("")
            .split('#')
            .next()
            .unwrap_or("");
        if candidate.starts_with("https://")
            && base.contains("sndcdn.com/assets/")
            && base.ends_with(".js")
            && !urls.iter().any(|existing: &String| existing == candidate)
        {
            urls.push(candidate.to_string());
        }
    }
    urls
}

pub fn extract_soundcloud_client_id(js: &str) -> Option<String> {
    let mut rest = js;
    while let Some(pos) = rest.find("client_id") {
        let after = &rest[pos + 9..];
        rest = after;
        let after = after.trim_start_matches('"').trim_start_matches('\'');
        let after = after.trim_start();
        let after = if let Some(s) = after.strip_prefix(':').or_else(|| after.strip_prefix('=')) {
            s.trim_start()
        } else {
            continue;
        };
        let after = if let Some(s) = after.strip_prefix('"').or_else(|| after.strip_prefix('\'')) {
            s
        } else {
            after
        };
        let id: String = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric())
            .map(|b| b as char)
            .collect();
        if (16..=64).contains(&id.len()) {
            return Some(id);
        }
    }
    None
}

/// Selects the best SoundCloud transcoding (full tracks first, then progressive audio/mpeg).
/// Returns `(transcoding_url, container_fmt, duration_secs)`.
pub fn select_soundcloud_transcoding(
    track_json: &Value,
) -> Option<(String, Option<String>, Option<u64>)> {
    let transcodings = track_json.pointer("/media/transcodings")?.as_array()?;
    let best = transcodings
        .iter()
        .filter_map(|t| {
            let url = t.get("url").and_then(Value::as_str)?.trim();
            if !is_http_url(url) {
                return None;
            }
            let protocol = t
                .pointer("/format/protocol")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let is_progressive = protocol.eq_ignore_ascii_case("progressive");
            let is_hls = protocol.eq_ignore_ascii_case("hls");
            if !is_progressive && !is_hls {
                return None;
            }
            let mime = t
                .pointer("/format/mime_type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let is_snipped = url.contains("/preview/")
                || t.get("snipped").and_then(Value::as_bool).unwrap_or(false);
            let is_mpeg = mime.to_ascii_lowercase().contains("audio/mpeg");
            let container_fmt = if is_hls {
                None
            } else {
                infer_container_fmt(mime, url)
            };
            Some(((!is_snipped, is_progressive, is_mpeg), url, container_fmt))
        })
        .max_by_key(|(rank, _, _)| *rank)?;
    let duration_secs = track_json
        .get("duration")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)))
        .map(|ms| ms.saturating_add(500) / 1000);
    Some((best.1.to_string(), best.2, duration_secs))
}

pub fn parse_soundcloud_stream_url_json(bytes: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let url = value.get("url")?.as_str()?.trim();
    is_http_url(url).then(|| url.to_string())
}

pub fn default_soundcloud_client_id_path() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        });
    base.join("flyplayer").join("sc_client_id")
}

fn load_soundcloud_client_id_from(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let id = raw.trim();
    ((8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| id.to_owned())
}

fn save_soundcloud_client_id_to(path: &Path, client_id: &str) {
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if std::fs::write(&tmp, client_id)
        .and_then(|()| std::fs::rename(&tmp, path))
        .is_err()
    {
        let _ = std::fs::remove_file(tmp);
    }
}

fn clear_soundcloud_client_id_at(path: &Path) {
    let _ = std::fs::remove_file(path);
}

fn clear_soundcloud_client_id() {
    let cell = SOUNDCLOUD_CLIENT_ID.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
    clear_soundcloud_client_id_at(&default_soundcloud_client_id_path());
}

fn get_or_discover_soundcloud_client_id(is_stale: &dyn Fn() -> bool) -> Option<(String, bool)> {
    let cell = SOUNDCLOUD_CLIENT_ID.get_or_init(|| Mutex::new(None));
    {
        let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = load_soundcloud_client_id_from(&default_soundcloud_client_id_path());
        }
        if let Some(id) = guard.as_ref() {
            return Some((id.clone(), true));
        }
    }
    if is_stale() {
        return None;
    }
    let agent = player_http_agent();
    let html_bytes = agent
        .get(SOUNDCLOUD_HOME_URL)
        .set("User-Agent", YOUTUBE_USER_AGENT)
        .call()
        .ok()
        .and_then(|resp| read_bounded_response_limit(resp, MAX_SOUNDCLOUD_BYTES))?;
    if is_stale() {
        return None;
    }
    let html = String::from_utf8_lossy(&html_bytes);
    let scripts = extract_soundcloud_script_urls(&html);
    drop(html_bytes);
    let mut found = None;
    for script_url in scripts.iter().rev().take(MAX_SOUNDCLOUD_SCRIPTS) {
        if is_stale() {
            return None;
        }
        let Ok(resp) = agent
            .get(script_url)
            .set("User-Agent", YOUTUBE_USER_AGENT)
            .call()
        else {
            continue;
        };
        if let Some(js_bytes) = read_response_prefix(resp, MAX_SOUNDCLOUD_BYTES) {
            let js = String::from_utf8_lossy(&js_bytes);
            found = extract_soundcloud_client_id(&js);
            if found.is_some() {
                break;
            }
        }
    }
    let id = found?;
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(id.clone());
    save_soundcloud_client_id_to(&default_soundcloud_client_id_path(), &id);
    Some((id, false))
}

fn soundcloud_get_bounded(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, bool> {
    match agent.get(url).set("User-Agent", YOUTUBE_USER_AGENT).call() {
        Ok(resp) => read_bounded_response_limit(resp, MAX_SOUNDCLOUD_BYTES).ok_or(false),
        Err(ureq::Error::Status(401 | 403, _)) => Err(true),
        Err(_) => Err(false),
    }
}

fn soundcloud_api_get_with_refresh(
    agent: &ureq::Agent,
    build_url: impl Fn(&str) -> String,
    is_stale: &dyn Fn() -> bool,
) -> Option<Vec<u8>> {
    for attempt in 0..2 {
        if is_stale() {
            return None;
        }
        let (client_id, used_cached_id) = get_or_discover_soundcloud_client_id(is_stale)?;
        if is_stale() {
            return None;
        }
        let url = build_url(&client_id);
        match soundcloud_get_bounded(agent, &url) {
            Ok(buf) => return Some(buf),
            Err(true) => {
                clear_soundcloud_client_id();
                if attempt == 0 && used_cached_id {
                    continue;
                }
                return None;
            }
            Err(false) => return None,
        }
    }
    None
}

enum SoundCloudSearchOutcome {
    Success {
        tracks: Vec<Track>,
        next_href: Option<String>,
    },
    Fallback,
    Stale,
}

fn is_valid_soundcloud_next_href(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.starts_with(SOUNDCLOUD_API_BASE) && is_http_url(trimmed)
}

fn append_soundcloud_client_id(next_href: &str, client_id: &str) -> String {
    let encoded_id = percent_encode_query(client_id);
    if let Some((base, query)) = next_href.split_once('?') {
        let mut params: Vec<&str> = query
            .split('&')
            .filter(|part| !part.is_empty() && !part.starts_with("client_id="))
            .collect();
        let fresh = format!("client_id={encoded_id}");
        params.push(&fresh);
        format!("{base}?{}", params.join("&"))
    } else {
        format!("{next_href}?client_id={encoded_id}")
    }
}

fn parse_soundcloud_tracks_json(bytes: &[u8], max_tracks: usize) -> (Vec<Track>, Option<String>) {
    let Ok(val) = serde_json::from_slice::<Value>(bytes) else {
        return (Vec::new(), None);
    };
    let (items, next_href) = if let Some(arr) = val.get("collection").and_then(Value::as_array) {
        let next = val
            .get("next_href")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| is_valid_soundcloud_next_href(s))
            .map(str::to_string);
        (arr.as_slice(), next)
    } else if let Some(arr) = val.as_array() {
        (arr.as_slice(), None)
    } else {
        return (Vec::new(), None);
    };

    let mut tracks = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        if tracks.len() >= max_tracks {
            break;
        }
        if !item.is_object() {
            continue;
        }
        if let Some(kind) = item.get("kind").and_then(Value::as_str) {
            if !kind.eq_ignore_ascii_case("track") {
                continue;
            }
        }
        let id = json_id(item);
        let Some(title) = first_non_empty_str(item, &["title"]) else {
            continue;
        };
        let Some(url) = first_non_empty_str(item, &["permalink_url"]).filter(|u| is_http_url(u))
        else {
            continue;
        };
        let dedupe_key = if !id.is_empty() {
            id.clone()
        } else {
            url.clone()
        };
        if !seen.insert(dedupe_key) {
            continue;
        }
        let artist = item
            .pointer("/user/username")
            .and_then(Value::as_str)
            .and_then(non_empty_opt)
            .or_else(|| {
                item.pointer("/user/full_name")
                    .and_then(Value::as_str)
                    .and_then(non_empty_opt)
            })
            .unwrap_or_else(|| extract_artist(item));
        let art_url = first_non_empty_str(item, &["artwork_url"])
            .filter(|u| is_http_url(u))
            .or_else(|| {
                item.pointer("/user/avatar_url")
                    .and_then(Value::as_str)
                    .and_then(non_empty_opt)
                    .filter(|u| is_http_url(u))
            })
            .unwrap_or_default();
        let duration = item
            .get("duration")
            .and_then(|d| d.as_f64().or_else(|| d.as_i64().map(|n| n as f64)))
            .map(|ms| (ms / 1000.0).round().max(0.0) as i32)
            .unwrap_or(0);
        let channel_id = item
            .pointer("/user/id")
            .and_then(json_value_id)
            .or_else(|| first_non_empty_str(item, &["uploader_id"]));
        let channel_url = item
            .pointer("/user/permalink_url")
            .and_then(Value::as_str)
            .and_then(non_empty_opt)
            .filter(|u| is_http_url(u));

        tracks.push(Track {
            id,
            title,
            artist,
            url,
            art_url,
            duration,
            source: SourceMode::SoundCloud.as_str().to_string(),
            channel_id,
            channel_url,
        });
    }
    (tracks, next_href)
}

fn try_direct_soundcloud_search(
    agent: &ureq::Agent,
    query: &str,
    offset: usize,
    next_href_hint: Option<&str>,
    gen: u64,
    gen_ref: &Arc<AtomicU64>,
) -> SoundCloudSearchOutcome {
    let is_stale = || gen_ref.load(Ordering::SeqCst) != gen;
    if is_stale() {
        crate::types::trim_allocator();
        return SoundCloudSearchOutcome::Stale;
    }
    let encoded_q = percent_encode_query(query);
    let buf = soundcloud_api_get_with_refresh(
        agent,
        |cid| {
            if let Some(href) = next_href_hint.filter(|h| is_valid_soundcloud_next_href(h)) {
                append_soundcloud_client_id(href, cid)
            } else {
                format!(
                    "{SOUNDCLOUD_API_BASE}/search/tracks?q={encoded_q}&client_id={}&limit={PAGE_SIZE}&offset={offset}&linked_partitioning=1",
                    percent_encode_query(cid)
                )
            }
        },
        &is_stale,
    );
    if is_stale() {
        drop(buf);
        crate::types::trim_allocator();
        return SoundCloudSearchOutcome::Stale;
    }
    let Some(buf) = buf else {
        crate::types::trim_allocator();
        return SoundCloudSearchOutcome::Fallback;
    };
    let (tracks, next_href) = parse_soundcloud_tracks_json(&buf, PAGE_SIZE);
    drop(buf);
    crate::types::trim_allocator();
    if tracks.is_empty() {
        SoundCloudSearchOutcome::Fallback
    } else {
        SoundCloudSearchOutcome::Success { tracks, next_href }
    }
}

pub fn artist_browser_url(
    artist_name: &str,
    channel_id: Option<&str>,
    channel_url: Option<&str>,
    source: SourceMode,
) -> Option<String> {
    if source == SourceMode::Local {
        return None;
    }
    if let Some(url) = channel_url.map(str::trim).filter(|u| is_http_url(u)) {
        return Some(url.to_string());
    }
    let cid = channel_id.map(str::trim).unwrap_or("");
    let name = artist_name.trim();
    match source {
        SourceMode::YouTube => {
            if !cid.is_empty() {
                Some(format!("https://www.youtube.com/channel/{cid}"))
            } else if !name.is_empty() {
                Some(format!(
                    "https://www.youtube.com/results?search_query={}",
                    percent_encode_query(name)
                ))
            } else {
                None
            }
        }
        SourceMode::SoundCloud => {
            if !name.is_empty() {
                Some(format!(
                    "https://soundcloud.com/search/sounds?q={}",
                    percent_encode_query(name)
                ))
            } else {
                None
            }
        }
        SourceMode::Local | SourceMode::Favorites | SourceMode::Playlists => None,
    }
}

fn fetch_yt_dlp_artist_tracks(
    target: &str,
    source_str: &str,
    gen: u64,
    current_gen: &AtomicU64,
) -> Result<Vec<Track>, String> {
    if current_gen.load(Ordering::SeqCst) != gen {
        return Ok(Vec::new());
    }
    let mut cmd = Command::new("yt-dlp");
    hide_window(&mut cmd);
    let mut child = cmd
        .env("PYTHONUNBUFFERED", "1")
        .args([
            "--no-config",
            "--flat-playlist",
            "-j",
            "--no-warnings",
            "--ignore-errors",
            "--skip-download",
            "--no-check-formats",
            "--socket-timeout",
            "10",
            "--playlist-end",
            "25",
            target,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to start yt-dlp: {e}"))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut tracks = Vec::new();
    let stderr_bytes = thread::scope(|scope| {
        let stderr_handle = thread::Builder::new()
            .name("fp-artist-stderr".into())
            .stack_size(128 * 1024)
            .spawn_scoped(scope, move || match stderr {
                Some(pipe) => {
                    crate::audio_ffmpeg::read_capped_and_drain(pipe, STDERR_CAP).unwrap_or_default()
                }
                None => Vec::new(),
            })
            .ok();

        if let Some(stdout) = stdout {
            for line in BufReader::new(stdout).lines() {
                if current_gen.load(Ordering::SeqCst) != gen {
                    let _ = child.kill();
                    break;
                }
                let Ok(line) = line else { break };
                if let Some(track) = parse_track_json(&line, source_str) {
                    tracks.push(track);
                    if tracks.len() >= MAX_ARTIST_TRACKS {
                        let _ = child.kill();
                        break;
                    }
                }
            }
        }
        if current_gen.load(Ordering::SeqCst) != gen {
            let _ = child.kill();
        }
        let status = child.wait().ok();
        let err = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        (status, err)
    });

    crate::types::trim_allocator();
    if current_gen.load(Ordering::SeqCst) != gen {
        return Ok(Vec::new());
    }
    if tracks.is_empty() {
        if let Some(status) = stderr_bytes.0 {
            if !status.success() {
                let text = String::from_utf8_lossy(&stderr_bytes.1);
                return Err(format_yt_dlp_error(status.code(), &text));
            }
        }
    }
    Ok(tracks)
}

fn fetch_innertube_browse_raw(
    agent: &ureq::Agent,
    browse_id: &str,
    params: Option<&str>,
    is_stale: &dyn Fn() -> bool,
) -> Option<Vec<u8>> {
    if is_stale() {
        return None;
    }
    let body = innertube_browse_body(browse_id, params);
    let response = agent
        .post(INNERTUBE_BROWSE_URL)
        .set("Content-Type", "application/json")
        .set("User-Agent", YOUTUBE_USER_AGENT)
        .set("Origin", "https://www.youtube.com")
        .set("Referer", "https://www.youtube.com/")
        .send_string(&body)
        .ok()?;
    if is_stale() {
        return None;
    }
    let buf = read_bounded_response(response)?;
    if is_stale() {
        drop(buf);
        return None;
    }
    Some(buf)
}

pub fn fetch_artist_tracks(
    agent_lock: &std::sync::OnceLock<ureq::Agent>,
    artist_name: &str,
    channel_id: Option<&str>,
    channel_url: Option<&str>,
    source: SourceMode,
    gen: u64,
    current_gen: &AtomicU64,
) -> Result<Vec<Track>, String> {
    let is_stale = || current_gen.load(Ordering::SeqCst) != gen;
    if is_stale() {
        return Ok(Vec::new());
    }
    let name = artist_name.trim();
    let cid = channel_id.map(str::trim).filter(|s| !s.is_empty());
    let curl = channel_url.map(str::trim).filter(|s| is_http_url(s));

    match source {
        SourceMode::YouTube => {
            let agent = get_or_init_search_agent(agent_lock);
            if let Some(browse_id) = cid {
                for params in [Some(YOUTUBE_VIDEOS_TAB_PARAMS), None] {
                    if is_stale() {
                        crate::types::trim_allocator();
                        return Ok(Vec::new());
                    }
                    if let Some(buf) =
                        fetch_innertube_browse_raw(agent, browse_id, params, &is_stale)
                    {
                        let tracks = parse_innertube_browse_json(
                            &buf,
                            MAX_ARTIST_TRACKS,
                            name,
                            Some(browse_id),
                            curl,
                        );
                        drop(buf);
                        crate::types::trim_allocator();
                        if !tracks.is_empty() {
                            return Ok(tracks);
                        }
                    }
                }
            }
            if is_stale() || name.is_empty() {
                return Ok(Vec::new());
            }
            let body = innertube_query_body(name);
            if let Ok(resp) = agent
                .post(INNERTUBE_SEARCH_URL)
                .set("Content-Type", "application/json")
                .set("User-Agent", YOUTUBE_USER_AGENT)
                .set("Origin", "https://www.youtube.com")
                .set("Referer", "https://www.youtube.com/")
                .send_string(&body)
            {
                if is_stale() {
                    crate::types::trim_allocator();
                    return Ok(Vec::new());
                }
                if let Some(buf) = read_bounded_response(resp) {
                    let parsed = (!is_stale())
                        .then(|| parse_innertube_search_json(&buf, PAGE_SIZE))
                        .flatten();
                    drop(buf);
                    crate::types::trim_allocator();
                    if let Some((tracks, _)) = parsed {
                        if !tracks.is_empty() {
                            return Ok(tracks);
                        }
                    }
                }
            }
            if is_stale() {
                return Ok(Vec::new());
            }
            fetch_yt_dlp_artist_tracks(
                &format!("ytsearch{MAX_ARTIST_TRACKS}:{name}"),
                SourceMode::YouTube.as_str(),
                gen,
                current_gen,
            )
        }
        SourceMode::SoundCloud => {
            let agent = get_or_init_search_agent(agent_lock);
            let mut resolved_uid = cid
                .filter(|id| id.bytes().all(|b| b.is_ascii_digit()))
                .map(str::to_string);
            if resolved_uid.is_none() {
                if let Some(sc_url) = curl.filter(|u| is_soundcloud_url(u)) {
                    let encoded = percent_encode_query(sc_url);
                    if let Some(buf) = soundcloud_api_get_with_refresh(
                        agent,
                        |client_id| {
                            format!(
                                "{SOUNDCLOUD_RESOLVE_URL}?url={encoded}&client_id={}",
                                percent_encode_query(client_id)
                            )
                        },
                        &is_stale,
                    ) {
                        if let Ok(val) = serde_json::from_slice::<Value>(&buf) {
                            let id = json_id(&val);
                            if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                                resolved_uid = Some(id);
                            }
                        }
                        drop(buf);
                        crate::types::trim_allocator();
                    }
                }
            }
            if is_stale() {
                return Ok(Vec::new());
            }
            if let Some(uid) = resolved_uid {
                if let Some(buf) = soundcloud_api_get_with_refresh(
                    agent,
                    |client_id| {
                        format!(
                            "{SOUNDCLOUD_API_BASE}/users/{uid}/tracks?client_id={}&limit={MAX_ARTIST_TRACKS}",
                            percent_encode_query(client_id)
                        )
                    },
                    &is_stale,
                ) {
                    let (tracks, _) = parse_soundcloud_tracks_json(&buf, MAX_ARTIST_TRACKS);
                    drop(buf);
                    crate::types::trim_allocator();
                    if !tracks.is_empty() {
                        return Ok(tracks);
                    }
                }
            }
            if is_stale() {
                return Ok(Vec::new());
            }
            if !name.is_empty() {
                let encoded = percent_encode_query(name);
                if let Some(buf) = soundcloud_api_get_with_refresh(
                    agent,
                    |client_id| {
                        format!(
                            "{SOUNDCLOUD_API_BASE}/search/tracks?q={encoded}&client_id={}&limit={PAGE_SIZE}",
                            percent_encode_query(client_id)
                        )
                    },
                    &is_stale,
                ) {
                    let (tracks, _) = parse_soundcloud_tracks_json(&buf, PAGE_SIZE);
                    drop(buf);
                    crate::types::trim_allocator();
                    if !tracks.is_empty() {
                        return Ok(tracks);
                    }
                }
            }
            if is_stale() {
                return Ok(Vec::new());
            }
            let target = if let Some(sc_url) = curl.filter(|u| is_soundcloud_url(u)) {
                sc_url.to_string()
            } else if !name.is_empty() {
                format!("scsearch{PAGE_SIZE}:{name}")
            } else {
                return Ok(Vec::new());
            };
            fetch_yt_dlp_artist_tracks(&target, SourceMode::SoundCloud.as_str(), gen, current_gen)
        }
        SourceMode::Local | SourceMode::Favorites | SourceMode::Playlists => Ok(Vec::new()),
    }
}

pub fn parse_search_suggestions_json(json: &str, max: usize) -> Vec<String> {
    if max == 0 {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    let Some(arr) = val
        .as_array()
        .and_then(|top| top.get(1))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in arr {
        let Some(raw) = item.as_str() else {
            continue;
        };
        let s = raw.trim();
        if s.is_empty() {
            continue;
        }
        let key = s.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(s.to_string());
            if out.len() >= max {
                break;
            }
        }
    }
    out
}

pub fn fetch_search_suggestions(
    agent_lock: &std::sync::OnceLock<ureq::Agent>,
    query: &str,
    gen: u64,
    current_gen: &AtomicU64,
) -> Vec<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() || current_gen.load(Ordering::SeqCst) != gen {
        return Vec::new();
    }
    let agent = agent_lock.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(3))
            .timeout_read(Duration::from_secs(3))
            .timeout(Duration::from_secs(3))
            .build()
    });
    let url = format!("{SUGGEST_QUERIES_URL}{}", percent_encode_query(trimmed));
    let response = match agent
        .get(&url)
        .set("User-Agent", YOUTUBE_USER_AGENT)
        .timeout(Duration::from_secs(3))
        .call()
    {
        Ok(resp) => resp,
        Err(_) => return Vec::new(),
    };
    if current_gen.load(Ordering::SeqCst) != gen {
        crate::types::trim_allocator();
        return Vec::new();
    }
    let buf = match read_bounded_response_limit(response, MAX_SUGGEST_BYTES) {
        Some(buf) => buf,
        None => {
            crate::types::trim_allocator();
            return Vec::new();
        }
    };
    if current_gen.load(Ordering::SeqCst) != gen {
        drop(buf);
        crate::types::trim_allocator();
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let suggestions = parse_search_suggestions_json(&text, MAX_SUGGESTIONS);
    drop(buf);
    crate::types::trim_allocator();
    suggestions
}

pub fn try_resolve_soundcloud_direct(
    url: &str,
    generation: Option<(&AtomicU64, u64)>,
) -> Option<ResolvedStream> {
    let trimmed = url.trim();
    let is_stale = || generation.is_some_and(|(g, expected)| g.load(Ordering::SeqCst) != expected);
    if is_stale() || !is_soundcloud_track_url(trimmed) {
        return None;
    }
    let result = (|| {
        let agent = player_http_agent();
        for attempt in 0..2 {
            if is_stale() {
                return None;
            }
            let (client_id, used_cached_id) = get_or_discover_soundcloud_client_id(&is_stale)?;
            if is_stale() {
                return None;
            }
            let resolve_url = format!(
                "{SOUNDCLOUD_RESOLVE_URL}?url={}&client_id={}",
                percent_encode_query(trimmed),
                percent_encode_query(&client_id)
            );
            let meta_bytes = match soundcloud_get_bounded(agent, &resolve_url) {
                Ok(buf) => buf,
                Err(true) => {
                    clear_soundcloud_client_id();
                    if attempt == 0 && used_cached_id {
                        continue;
                    }
                    return None;
                }
                Err(false) => return None,
            };
            if is_stale() {
                return None;
            }
            let track_json: Value = serde_json::from_slice(&meta_bytes).ok()?;
            drop(meta_bytes);
            let (transcoding_url, container_fmt, duration_secs) =
                select_soundcloud_transcoding(&track_json)?;
            let sep = if transcoding_url.contains('?') {
                '&'
            } else {
                '?'
            };
            let media_url = format!(
                "{transcoding_url}{sep}client_id={}",
                percent_encode_query(&client_id)
            );
            let stream_bytes = match soundcloud_get_bounded(agent, &media_url) {
                Ok(buf) => buf,
                Err(true) => {
                    clear_soundcloud_client_id();
                    if attempt == 0 && used_cached_id {
                        continue;
                    }
                    return None;
                }
                Err(false) => return None,
            };
            if is_stale() {
                return None;
            }
            let stream_url = parse_soundcloud_stream_url_json(&stream_bytes)?;
            return Some(ResolvedStream {
                url: stream_url,
                user_agent: Some(YOUTUBE_USER_AGENT.to_string()),
                referer: Some("https://soundcloud.com/".to_string()),
                duration_secs,
                container_fmt,
                client_idx: None,
                is_live: false,
            });
        }
        None
    })();
    crate::types::trim_allocator();
    if is_stale() {
        return None;
    }
    result
}

pub fn parse_innertube_player_stream(bytes: &[u8], user_agent: &str) -> Option<ResolvedStream> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    if let Some(status) = value.pointer("/playabilityStatus/status") {
        if status.as_str() != Some("OK") {
            return None;
        }
    }
    let number = |value: &Value| {
        value
            .as_u64()
            .or_else(|| value.as_str()?.parse::<u64>().ok())
    };
    let streaming = value.get("streamingData")?;
    let format = ["adaptiveFormats", "formats"].iter().find_map(|key| {
        streaming
            .get(key)?
            .as_array()?
            .iter()
            .filter(|format| {
                format.get("signatureCipher").is_none()
                    && format.get("cipher").is_none()
                    && format
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .is_some_and(|mime| mime.starts_with("audio/"))
                    && format
                        .get("url")
                        .and_then(Value::as_str)
                        .is_some_and(is_http_url)
            })
            .max_by_key(|format| {
                let mime = format
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let codec_rank = if mime.contains("opus") || mime.contains("audio/webm") {
                    2
                } else if mime.contains("audio/mp4") || mime.contains("mp4a") {
                    1
                } else {
                    0
                };
                let bitrate = format
                    .get("averageBitrate")
                    .and_then(number)
                    .or_else(|| format.get("bitrate").and_then(number))
                    .unwrap_or(0);
                (codec_rank, bitrate)
            })
    })?;
    let duration_secs = format
        .get("approxDurationMs")
        .and_then(number)
        .map(|ms| ms.saturating_add(500) / 1000)
        .or_else(|| {
            value
                .pointer("/videoDetails/lengthSeconds")
                .and_then(number)
        });
    let url = format.get("url")?.as_str()?.trim();
    let mime = format
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some(ResolvedStream {
        url: url.to_string(),
        user_agent: stream_header_value(user_agent),
        referer: Some("https://www.youtube.com/".to_string()),
        duration_secs,
        container_fmt: infer_container_fmt(mime, url),
        client_idx: None,
        is_live: value
            .pointer("/videoDetails/isLive")
            .and_then(Value::as_bool)
            == Some(true)
            || value
                .pointer("/microformat/playerMicroformatRenderer/liveBroadcastDetails/isLiveNow")
                .and_then(Value::as_bool)
                == Some(true),
    })
}

fn yt_player_client_order(preferred: u8) -> [usize; YT_CLIENTS] {
    let first = usize::from(preferred);
    let first = if first < YT_CLIENTS { first } else { 0 };
    std::array::from_fn(|i| (first + i) % YT_CLIENTS)
}

pub(crate) fn confirm_yt_client(idx: u8) {
    if usize::from(idx) < YT_CLIENTS {
        LAST_WORKING_YT_CLIENT.store(idx, Ordering::Relaxed);
    }
}

pub(crate) fn reject_yt_client(idx: u8, rejected: &mut u8) {
    if usize::from(idx) < YT_CLIENTS {
        *rejected |= 1 << idx;
        let next = (idx + 1) % YT_CLIENTS as u8;
        LAST_WORKING_YT_CLIENT.store(next, Ordering::Relaxed);
    }
}

fn try_yt_player_clients(
    rejected: u8,
    is_stale: impl Fn() -> bool,
    mut resolve: impl FnMut(usize) -> Option<ResolvedStream>,
) -> Option<ResolvedStream> {
    for idx in yt_player_client_order(LAST_WORKING_YT_CLIENT.load(Ordering::Relaxed)) {
        if rejected & (1 << idx) != 0 {
            continue;
        }
        if is_stale() {
            return None;
        }
        let parsed = resolve(idx);
        crate::types::trim_allocator();
        if is_stale() {
            return None;
        }
        if let Some(mut stream) = parsed {
            stream.client_idx = Some(idx as u8);
            return Some(stream);
        }
    }
    None
}

pub fn try_resolve_youtube_innertube(
    rejected: u8,
    video_id: &str,
    generation: Option<(&AtomicU64, u64)>,
) -> Option<ResolvedStream> {
    let is_stale = || generation.is_some_and(|(g, expected)| g.load(Ordering::SeqCst) != expected);
    if is_stale() || !is_youtube_video_id(video_id) {
        return None;
    }
    let agent = player_http_agent();
    let clients = youtube_innertube_clients();
    try_yt_player_clients(rejected, is_stale, |idx| {
        let (context, user_agent) = &clients[idx];
        let body = player_body(context, video_id);
        let mut request = agent.post(INNERTUBE_PLAYER_URL);
        if context["client"]["clientName"] == "VISIONOS" {
            let page = agent
                .get(&format!("https://www.youtube.com/watch?v={video_id}"))
                .set("User-Agent", user_agent)
                .call()
                .ok()?;
            let mut prefix = Vec::new();
            page.into_reader()
                .take(256 * 1024)
                .read_to_end(&mut prefix)
                .ok()?;
            let visitor = watch_visitor(&String::from_utf8_lossy(&prefix))?;
            if is_stale() {
                return None;
            }
            request = request.set("X-Goog-Visitor-Id", &visitor);
        }
        let response = request
            .set("Content-Type", "application/json")
            .set("User-Agent", user_agent)
            .set("Origin", "https://www.youtube.com")
            .set("Referer", "https://www.youtube.com/")
            .send_string(&body)
            .ok()?;
        if is_stale() {
            return None;
        }
        let buf = read_bounded_response(response)?;
        if is_stale() {
            None
        } else {
            parse_innertube_player_stream(&buf, user_agent)
        }
    })
}

pub fn parse_ytdlp_print_line(line: &str) -> Option<ResolvedStream> {
    let fields: Vec<_> = line.split('\t').map(str::trim).collect();
    let (is_live, fields) = match fields.as_slice() {
        [live, rest @ ..] if rest.len() == 5 => (live.eq_ignore_ascii_case("true"), rest),
        fields => (false, fields),
    };
    let (duration, headers, referer, ext, url) = match fields {
        [duration, headers, url] => (*duration, *headers, None, "", *url),
        [duration, headers, referer, url] => {
            (*duration, *headers, stream_header_value(referer), "", *url)
        }
        [duration, headers, referer, ext, url] => (
            *duration,
            *headers,
            stream_header_value(referer),
            *ext,
            *url,
        ),
        _ => return None,
    };
    if !is_http_url(url) {
        return None;
    }
    let (user_agent, referer) = match serde_json::from_str::<Value>(headers) {
        Ok(Value::Object(headers)) => {
            let header = |name: &str| {
                headers.iter().find_map(|(key, value)| {
                    if key.eq_ignore_ascii_case(name) {
                        value.as_str().and_then(stream_header_value)
                    } else {
                        None
                    }
                })
            };
            (header("User-Agent"), header("Referer").or(referer))
        }
        Err(_) => (stream_header_value(headers), referer),
        _ => (None, referer),
    };
    Some(ResolvedStream {
        url: url.to_string(),
        user_agent,
        referer,
        duration_secs: duration
            .parse::<f64>()
            .ok()
            .filter(|d| d.is_finite() && *d >= 0.0)
            .map(|d| d.round() as u64),
        container_fmt: infer_container_fmt(ext, url),
        client_idx: None,
        is_live,
    })
}

pub(crate) fn alternate_upload(
    track: &Track,
    generation: &Arc<AtomicU64>,
    expected: u64,
) -> Option<String> {
    let query = format!("{} {}", track.title.trim(), track.artist.trim());
    let HttpSearchOutcome::Success { tracks, .. } = fetch_innertube_page(
        player_http_agent(),
        &innertube_query_body(query.trim()),
        expected,
        generation,
    ) else {
        return None;
    };
    select_alternate(track, tracks)
}

fn select_alternate(original: &Track, tracks: Vec<Track>) -> Option<String> {
    use crate::spotify_port::{score_candidate, Candidate, SpotifyTrack, MIN_CONFIDENCE_SCORE};
    let failed = extract_youtube_video_id(&original.url)?;
    let target = SpotifyTrack {
        title: original.title.clone(),
        artist: original.artist.clone(),
        duration_ms: original.duration.max(0) as u64 * 1000,
    };
    let artist = target.artist.trim().to_lowercase();
    let words = |text: &str| {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let artist = words(artist.trim_end_matches(" - topic"));
    let title = target.title.trim().to_lowercase();
    let artist_phrase = format!(" {artist} ");
    let names_artist = |text: &str| format!(" {} ", words(text)).contains(&artist_phrase);
    tracks
        .into_iter()
        .filter_map(|track| {
            let id = extract_youtube_video_id(&track.url)?;
            let candidate_title = track.title.to_lowercase();
            if id == failed
                || title.is_empty()
                || !candidate_title.contains(&title)
                || (original.duration > 0
                    && (track.duration <= 0 || original.duration.abs_diff(track.duration) > 15))
            {
                return None;
            }
            if !matches!(artist.as_str(), "" | "unknown" | "unknown artist")
            && !names_artist(&track.artist.to_lowercase())
            // The shared song title alone cannot establish the artist.
            && !names_artist(&candidate_title.replace(&title, " "))
            {
                return None;
            }
            let candidate = Candidate {
                uploader: track.artist.clone(),
                track,
            };
            let score = score_candidate(&target, &candidate);
            (score >= MIN_CONFIDENCE_SCORE).then_some((score, candidate.track.url))
        })
        .max_by_key(|(score, _)| *score)
        .map(|(_, url)| url)
}

fn build_ytdlp_resolve_args(url: &str) -> Vec<&str> {
    let mut args = vec![
        "--no-config",
        "--no-cache-dir",
        "--no-warnings",
        "--no-playlist",
        "--socket-timeout",
        "8",
    ];
    if extract_youtube_video_id(url).is_some() {
        args.push("--extractor-args");
        args.push("youtube:player_client=visionos,default");
    }
    args.extend([
        "-f",
        "bestaudio[ext=webm]/bestaudio[ext=m4a]/bestaudio/best",
        "--print",
        // A dotted User-Agent lookup can return "NA"; print the full header object.
        "%(is_live)s\t%(duration)s\t%(http_headers)j\t%(referer)s\t%(ext)s\t%(url)s",
        url,
    ]);
    args
}

pub(crate) fn resolve_stream_via_ytdlp_with_generation(
    url: &str,
    active_pid: &Arc<Mutex<Option<u32>>>,
    generation: Option<(&AtomicU64, u64)>,
) -> Result<ResolvedStream, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("Empty track URL".to_string());
    }
    if generation.is_some_and(|(g, expected)| g.load(Ordering::SeqCst) != expected) {
        return Err("Stream resolution cancelled".to_string());
    }

    let mut cmd = Command::new("yt-dlp");
    hide_window(&mut cmd);
    crate::download::own_process_group(&mut cmd);
    cmd.args(build_ytdlp_resolve_args(trimmed))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let result = crate::audio_ffmpeg::output_cancellable(&mut cmd, active_pid, generation)
        .map_err(|e| format!("Failed to run yt-dlp: {e}"))
        .and_then(|output| {
            if generation.is_some_and(|(g, expected)| g.load(Ordering::SeqCst) != expected) {
                return Err("Stream resolution cancelled".to_string());
            }
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(format_yt_dlp_error(output.status.code(), &stderr));
            }
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .find_map(parse_ytdlp_print_line)
                .ok_or_else(|| "yt-dlp returned no stream URL".to_string())
        });
    crate::types::trim_allocator();
    result
}

/// Pure-Rust fast stream resolution (YouTube InnerTube / direct SoundCloud).
/// Never spawns subprocesses (`yt-dlp`), safe for speculative pre-resolve.
pub fn try_resolve_fast_only(
    url: &str,
    generation: Option<(&AtomicU64, u64)>,
) -> Option<ResolvedStream> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(video_id) = extract_youtube_video_id(trimmed) {
        return try_resolve_youtube_innertube(0, &video_id, generation);
    }
    if is_soundcloud_track_url(trimmed) {
        return try_resolve_soundcloud_direct(trimmed, generation);
    }
    None
}

pub(crate) fn resolve_stream_with_generation(
    rejected: u8,
    url: &str,
    active_pid: &Arc<Mutex<Option<u32>>>,
    generation: Option<(&AtomicU64, u64)>,
) -> Result<ResolvedStream, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("Empty track URL".to_string());
    }

    if let Some(video_id) = extract_youtube_video_id(trimmed) {
        if let Some(stream) = try_resolve_youtube_innertube(rejected, &video_id, generation) {
            return Ok(stream);
        }
    } else if is_soundcloud_track_url(trimmed) {
        if let Some(stream) = try_resolve_soundcloud_direct(trimmed, generation) {
            return Ok(stream);
        }
    }
    resolve_stream_via_ytdlp_with_generation(trimmed, active_pid, generation)
}

pub fn resolve_stream_cancellable(
    url: &str,
    active_pid: &Arc<Mutex<Option<u32>>>,
) -> Result<ResolvedStream, String> {
    resolve_stream_with_generation(0, url, active_pid, None)
}

pub fn resolve_stream(url: &str) -> Result<ResolvedStream, String> {
    resolve_stream_cancellable(url, &Arc::new(Mutex::new(None)))
}

#[allow(dead_code)]
pub fn resolve_playlist_url(
    url: &str,
    cancel: &AtomicBool,
) -> Result<(String, Vec<Track>), String> {
    check_playlist_cancel(cancel)?;
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("Empty playlist URL".to_string());
    }
    let source_str = if trimmed.contains("soundcloud.com") {
        SourceMode::SoundCloud.as_str()
    } else {
        SourceMode::YouTube.as_str()
    };

    let mut cmd = Command::new("yt-dlp");
    hide_window(&mut cmd);
    cmd.args([
        "--lazy-playlist",
        "--flat-playlist",
        "--playlist-end",
        "500",
        "-j",
        "--no-warnings",
        "--socket-timeout",
        "15",
        trimmed,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    resolve_playlist_command(cmd, source_str, cancel)
}

fn resolve_playlist_command(
    mut command: Command,
    source_str: &str,
    cancel: &AtomicBool,
) -> Result<(String, Vec<Track>), String> {
    check_playlist_cancel(cancel)?;
    crate::download::own_process_group(&mut command);
    let mut child = command
        .spawn()
        .map_err(|e| format!("Failed to start yt-dlp: {e}"))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let finished = AtomicBool::new(false);
    let pid = child.id();
    let result = thread::scope(|scope| {
        let monitor = thread::Builder::new()
            .name("playlist-cancel".into())
            .stack_size(64 * 1024)
            .spawn_scoped(scope, || {
                while !finished.load(Ordering::Acquire) {
                    if cancel.load(Ordering::Acquire) {
                        crate::download::kill_pid(pid);
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            });
        if let Err(error) = monitor {
            crate::download::kill_pid(pid);
            let _ = child.wait();
            return Err(error.to_string());
        }
        let result = (|| {
            let stderr_handle = thread::Builder::new()
                .name("fp-playlist-stderr".into())
                .stack_size(128 * 1024)
                .spawn_scoped(scope, move || match stderr {
                    Some(pipe) => crate::audio_ffmpeg::read_capped_and_drain(pipe, STDERR_CAP)
                        .unwrap_or_default(),
                    None => Vec::new(),
                })
                .ok();

            let mut title = None;
            let mut tracks = Vec::new();
            if let Some(stdout) = stdout {
                let mut reader = BufReader::new(stdout);
                let mut line_buf = Vec::new();
                loop {
                    check_playlist_cancel(cancel)?;
                    line_buf.clear();
                    match reader.read_until(b'\n', &mut line_buf) {
                        Ok(0) => break,
                        Ok(_) => {
                            let text = String::from_utf8_lossy(&line_buf);
                            let line = text.trim();
                            if line.is_empty() {
                                continue;
                            }
                            let Ok(val) = serde_json::from_str::<Value>(line) else {
                                continue;
                            };
                            if title.is_none() {
                                title = first_non_empty_str(&val, &["playlist_title", "playlist"]);
                            }
                            if val.get("_type").and_then(Value::as_str) == Some("playlist") {
                                continue;
                            }
                            if let Some(track) = parse_track_value(&val, source_str) {
                                tracks.push(track);
                                if tracks.len() >= MAX_PLAYLIST_IMPORT_TRACKS {
                                    crate::download::kill_pid(pid);
                                    break;
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }

            let status = child
                .wait()
                .map_err(|e| format!("Failed to wait for yt-dlp: {e}"))?;
            finished.store(true, Ordering::Release);
            let stderr_bytes = stderr_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();
            check_playlist_cancel(cancel)?;
            if !status.success() && tracks.len() < MAX_PLAYLIST_IMPORT_TRACKS {
                let stderr = String::from_utf8_lossy(&stderr_bytes);
                return Err(format_yt_dlp_error(status.code(), &stderr));
            }
            if tracks.is_empty() {
                return Err("No tracks found in playlist".to_string());
            }
            Ok((
                title.unwrap_or_else(|| "Imported Playlist".to_string()),
                tracks,
            ))
        })();
        if !finished.swap(true, Ordering::AcqRel) {
            crate::download::kill_pid(pid);
            let _ = child.wait();
        }
        result
    });
    crate::types::trim_allocator();
    result
}

/// Resolves a list of individual track URLs (YouTube / SoundCloud) into playable tracks.
/// Unsupported URLs (e.g. Spotify tracks) are skipped with a notice.
pub fn resolve_track_urls(urls: &[String]) -> (Vec<Track>, Vec<String>) {
    let mut tracks = Vec::with_capacity(urls.len());
    let mut notices = Vec::new();
    let mut seen = HashSet::new();

    for raw in urls {
        let url = raw.trim();
        if !is_http_url(url) || !seen.insert(url.to_string()) {
            continue;
        }
        if crate::spotify_port::extract_spotify_resource(url).is_some()
            || crate::spotify_port::extract_spotify_short_url(url).is_some()
        {
            let cancel = Arc::new(AtomicBool::new(false));
            match crate::spotify_port::port_spotify_playlist(url, cancel, |_, _, _| {}) {
                Ok(port) if !port.tracks.is_empty() => tracks.extend(port.tracks),
                Ok(_) => notices.push(format!("No tracks matched for Spotify link: {url}")),
                Err(err) => notices.push(format!("Skipped Spotify link ({err}): {url}")),
            }
            continue;
        }
        if crate::spotify_port::contains_spotify_link(url) {
            notices.push(format!(
                "Skipped unsupported Spotify link (playlists/albums only): {url}"
            ));
            continue;
        }
        let is_sc = url.to_ascii_lowercase().contains("soundcloud.com");
        let source = if is_sc {
            SourceMode::SoundCloud
        } else {
            SourceMode::YouTube
        };
        let source_str = source.as_str();

        let mut cmd = Command::new("yt-dlp");
        hide_window(&mut cmd);
        let output = cmd
            .args([
                "--no-playlist",
                "--skip-download",
                "--no-warnings",
                "--socket-timeout",
                "10",
                "-j",
                url,
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();

        if let Ok(out) = output {
            if out.status.success() {
                if let Some(first_line) = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .find(|l| !l.trim().is_empty())
                {
                    if let Some(track) = parse_track_json(first_line, source_str) {
                        tracks.push(track);
                        continue;
                    }
                }
            }
        }

        // Fall back to a direct playable Track for recognized YouTube/SoundCloud links.
        if let Some(vid) = extract_youtube_video_id(url) {
            tracks.push(Track {
                id: vid.clone(),
                title: format!("YouTube ({vid})"),
                artist: String::new(),
                url: url.to_string(),
                source: SourceMode::YouTube.as_str().to_string(),
                ..Default::default()
            });
        } else if is_sc {
            let slug = url
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or("SoundCloud Track");
            tracks.push(Track {
                id: url.to_string(),
                title: slug.replace('-', " "),
                artist: String::new(),
                url: url.to_string(),
                source: SourceMode::SoundCloud.as_str().to_string(),
                ..Default::default()
            });
        } else {
            notices.push(format!("Skipped unsupported URL: {url}"));
        }
    }

    crate::types::trim_allocator();
    (tracks, notices)
}

#[cfg(test)]
mod tests {
    fn playlist_video(index: usize) -> Value {
        serde_json::json!({"playlistVideoRenderer": {
            "videoId": format!("{index:011}"), "title": {"simpleText": format!("Song {index}")},
            "shortBylineText": {"runs": [{"text": "Artist"}]}, "lengthText": {"simpleText": "3:05"}
        }})
    }

    #[test]
    fn playlist_import_youtube_parser_metadata_unavailable_and_music() {
        let bytes = serde_json::to_vec(&serde_json::json!({
            "header": {"playlistHeaderRenderer": {"title": {"simpleText": "My Mix"}}},
            "contents": [playlist_video(1), playlist_video(1),
                {"playlistVideoRenderer": {"videoId": "00000000002", "title": {"simpleText": "Private video"}}},
                {"playlistVideoRenderer": {"videoId": "00000000003", "title": {"simpleText": "[Deleted video]"}}},
                {"playlistVideoRenderer": {"title": {"simpleText": "Missing ID"}}},
                {"playlistVideoRenderer": {"isPlayable": false, "videoId": "00000000004"}},
                {"musicResponsiveListItemRenderer": {"playlistItemData": {"videoId": "00000000005"},
                    "flexColumns": [{"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Music song"}]}}}]}},
                {"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "next"}}}}
            ]
        })).unwrap();
        let page = parse_innertube_playlist_page(&bytes).unwrap();
        assert_eq!(page.title, "My Mix");
        assert_eq!(page.tracks.len(), 2);
        assert_eq!(page.tracks[0].artist, "Artist");
        assert_eq!(page.tracks[0].duration, 185);
        assert_eq!(page.tracks[1].title, "Music song");
        assert_eq!(page.skipped_count, 4);
        assert_eq!(page.continuation.as_deref(), Some("next"));
        for header in [
            serde_json::json!({"metadata": {"playlistMetadataRenderer": {"title": "Metadata"}}}),
            serde_json::json!({"microformat": {"microformatDataRenderer": {"title": "Metadata"}}}),
            serde_json::json!({"header": {"pageHeaderViewModel": {"title": {"dynamicTextViewModel": {"text": {"content": "Metadata"}}}}}}),
        ] {
            assert_eq!(
                parse_innertube_playlist_page(&serde_json::to_vec(&header).unwrap())
                    .unwrap()
                    .title,
                "Metadata"
            );
        }
    }

    #[test]
    fn playlist_import_youtube_pagination_caps_deduplicates_and_stops() {
        let cancel = AtomicBool::new(false);
        let mut calls = 0;
        let mut updates = Vec::new();
        let result = import_innertube_playlist_pages(&cancel, |token| {
            assert_eq!(token, if calls == 0 { None } else { Some("next") });
            let start = calls * 299;
            calls += 1;
            Ok(serde_json::to_vec(&serde_json::json!({"contents": (start..start + 300).map(playlist_video).collect::<Vec<_>>(),
                "continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "next"}}}})).unwrap())
        }, Some(&mut |found, skipped| updates.push((found, skipped)))).unwrap();
        assert_eq!(result.tracks.len(), 500);
        assert_eq!(result.tracks[300].id, "00000000300");
        assert_eq!(calls, 2);
        assert_eq!(updates, vec![(300, 0), (500, 0)]);
        calls = 0;
        let result = import_innertube_playlist_pages(&cancel, |_| {
            calls += 1;
            Ok(serde_json::to_vec(&serde_json::json!({"contents": [playlist_video(1)],
                "continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "repeat"}}}})).unwrap())
        }, None).unwrap();
        assert_eq!(calls, 2);
        assert_eq!(result.tracks.len(), 1);
        calls = 0;
        import_innertube_playlist_pages(&cancel, |_| {
            calls += 1;
            Ok(serde_json::to_vec(&serde_json::json!({"contents": [playlist_video(calls)],
                "continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": calls.to_string()}}}})).unwrap())
        }, None).unwrap();
        assert_eq!(calls, 100);
    }

    #[test]
    fn playlist_import_youtube_errors_and_cancellation() {
        for bytes in [
            br#"{"alerts":[{"alertRenderer":{"type":"ERROR","text":{"simpleText":"Private"}}}]}"#
                .as_slice(),
            br#"{"errorMessage":"Unavailable"}"#,
            br#"{"error":{"code":404}}"#,
            b"invalid",
        ] {
            assert!(parse_innertube_playlist_page(bytes).is_err());
        }
        let cancel = AtomicBool::new(false);
        assert!(
            import_innertube_playlist_pages(&cancel, |_| Ok(b"{}".to_vec()), None)
                .unwrap_err()
                .contains("empty")
        );
        cancel.store(true, Ordering::SeqCst);
        assert!(
            import_innertube_playlist_pages(&cancel, |_| panic!("cancelled fetch"), None).is_err()
        );
        cancel.store(false, Ordering::SeqCst);
        assert!(import_innertube_playlist_pages(
            &cancel,
            |_| {
                cancel.store(true, Ordering::SeqCst);
                Ok(b"{}".to_vec())
            },
            None
        )
        .is_err());
    }

    fn soundcloud_set_track(id: u64) -> Value {
        serde_json::json!({"kind": "track", "id": id, "title": format!("Track {id}"),
            "permalink_url": format!("https://soundcloud.com/user/track-{id}"), "streamable": true,
            "duration": 123000, "user": {"username": "Artist"}})
    }

    #[test]
    fn soundcloud_redirect_preserves_path_and_rechecks_destination() {
        let cancel = AtomicBool::new(false);
        for host in ["SoundCloud.Com", "example.test"] {
            let result = resolve_soundcloud_set_link_with("https://On.SoundCloud.com/AbC", &cancel,
                |_| Ok(format!("//{host}/user/sets/MyMix")));
            if host == "example.test" { assert!(result.is_err()); }
            else { assert_eq!(result.unwrap(), "https://SoundCloud.Com/user/sets/MyMix"); }
        }
    }

    #[test]
    fn private_sets_and_blocked_stubs_never_enter_hydration() {
        let mut set = serde_json::json!({"kind":"playlist", "title":"Set", "sharing":"private",
            "tracks":[{"id":1,"streamable":false}, {"id":2,"policy":"BLOCK"}, soundcloud_set_track(3)]});
        assert!(parse_soundcloud_set_json(&serde_json::to_vec(&set).unwrap()).is_err());
        set["sharing"] = "public".into();
        let result = hydrate_soundcloud_set(set, &AtomicBool::new(false), |_| panic!("blocked stub"), None).unwrap();
        assert_eq!(result.tracks.len(), 1);
        assert_eq!(result.skipped_count, 2);
    }

    #[test]
    fn short_link_single_track_response_imports_one_track() {
        let cancel = AtomicBool::new(false);
        let destination =
            resolve_soundcloud_set_link_with("https://on.soundcloud.com/token", &cancel, |url| {
                assert_eq!(url, "https://on.soundcloud.com/token");
                Ok("https://soundcloud.com/user/track-42".into())
            })
            .unwrap();
        assert_eq!(destination, "https://soundcloud.com/user/track-42");
        let result = soundcloud_single_track_import(soundcloud_set_track(42), &cancel).unwrap();
        assert_eq!(result.title, "Track 42");
        assert_eq!(result.tracks.len(), 1);
        assert_eq!(result.tracks[0].url, "https://soundcloud.com/user/track-42");
        cancel.store(true, Ordering::SeqCst);
        assert!(soundcloud_single_track_import(soundcloud_set_track(42), &cancel).is_err());
        assert!(resolve_soundcloud_set_link(
            "https://soundcloud.com/user/track-42",
            &AtomicBool::new(false)
        )
        .is_ok());
        assert!(resolve_playlist_url("https://example.test/list", &cancel).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn generic_playlist_fallback_enforces_track_cap() {
        let mut command = Command::new("sh");
        command.args(["-c", "index=0; while [ $index -lt 510 ]; do printf '{\"id\":\"%s\",\"title\":\"Track\",\"webpage_url\":\"https://youtube.com/watch?v=%s\"}\\n' \"$index\" \"$index\"; index=$((index+1)); done"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let (_, tracks) =
            resolve_playlist_command(command, "youtube", &AtomicBool::new(false)).unwrap();
        assert_eq!(tracks.len(), MAX_PLAYLIST_IMPORT_TRACKS);
        assert_eq!(tracks.last().unwrap().id, "499");
    }

    #[cfg(unix)]
    #[test]
    fn generic_playlist_cancel_interrupts_blocked_stdout() {
        let cancel = AtomicBool::new(false);
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut command = Command::new("sh");
                command
                    .args(["-c", "trap '' TERM; sleep 30"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                resolve_playlist_command(command, "youtube", &cancel)
            });
            thread::sleep(Duration::from_millis(100));
            let start = Instant::now();
            cancel.store(true, Ordering::SeqCst);
            assert!(worker.join().unwrap().unwrap_err().contains("cancelled"));
            assert!(start.elapsed() < Duration::from_secs(3));
        });
    }

    #[test]
    fn playlist_import_soundcloud_hydration_order_skips_and_progress() {
        let mut blocked = soundcloud_set_track(4);
        blocked["policy"] = "BLOCK".into();
        let mut unstreamable = soundcloud_set_track(5);
        unstreamable["streamable"] = false.into();
        let bytes = serde_json::to_vec(&serde_json::json!({"kind": "playlist", "title": "SC Mix", "tracks": [
            soundcloud_set_track(1), {"id": 2}, soundcloud_set_track(3), blocked, unstreamable, {"id": 6}, {}
        ]})).unwrap();
        let set = parse_soundcloud_set_json(&bytes).unwrap();
        let mut updates = Vec::new();
        let result = hydrate_soundcloud_set(
            set,
            &AtomicBool::new(false),
            |ids| {
                assert_eq!(ids, &[2, 6]);
                Ok(serde_json::to_vec(&vec![soundcloud_set_track(2)]).unwrap())
            },
            Some(&mut |found, skipped| updates.push((found, skipped))),
        )
        .unwrap();
        assert_eq!(result.title, "SC Mix");
        assert_eq!(
            result
                .tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            vec!["1", "2", "3"]
        );
        assert_eq!(result.tracks[0].duration, 123);
        assert_eq!(result.tracks[0].artist, "Artist");
        assert_eq!(result.skipped_count, 4);
        assert_eq!(updates, vec![(3, 4)]);
    }

    #[test]
    fn playlist_import_soundcloud_cap_batches_invalid_private_and_cancel() {
        let bytes = serde_json::to_vec(
            &serde_json::json!({"kind": "playlist", "title": "Big", "tracks":
            (0..600).map(|id| serde_json::json!({"id": id})).collect::<Vec<_>>() }),
        )
        .unwrap();
        let set = parse_soundcloud_set_json(&bytes).unwrap();
        assert_eq!(set["tracks"].as_array().unwrap().len(), 500);
        let mut calls = 0;
        let cancel = AtomicBool::new(false);
        let result = hydrate_soundcloud_set(
            set,
            &cancel,
            |ids| {
                assert_eq!(ids.len(), 50);
                calls += 1;
                Ok(serde_json::to_vec(
                    &ids.iter()
                        .rev()
                        .copied()
                        .map(soundcloud_set_track)
                        .collect::<Vec<_>>(),
                )
                .unwrap())
            },
            None,
        )
        .unwrap();
        assert_eq!(calls, 10);
        assert_eq!(result.tracks.len(), 500);
        assert_eq!(result.tracks[499].id, "499");
        for bytes in [
            b"{}".as_slice(),
            br#"{"kind":"track","title":"Single","tracks":[]}"#,
            br#"{"errors":[{"error_message":"404 - Not Found"}]}"#,
            b"invalid",
        ] {
            assert!(parse_soundcloud_set_json(bytes).is_err());
        }
        let empty =
            parse_soundcloud_set_json(br#"{"kind":"playlist","title":"Private","tracks":[]}"#)
                .unwrap();
        assert!(hydrate_soundcloud_set(empty, &cancel, |_| panic!("no tracks"), None).is_err());
        let set = parse_soundcloud_set_json(&bytes).unwrap();
        cancel.store(true, Ordering::SeqCst);
        assert!(hydrate_soundcloud_set(set, &cancel, |_| panic!("cancelled fetch"), None).is_err());
        assert!(
            resolve_soundcloud_set_link("https://evil.test/set", &AtomicBool::new(false)).is_err()
        );
        assert!(resolve_soundcloud_set_link(
            "https://soundcloud.com/user/track",
            &AtomicBool::new(false)
        )
        .is_ok());
    }

    #[test]
    fn playlist_import_parsers_fit_small_worker_stack() {
        let mut nested =
            serde_json::json!({"contents": (0..500).map(playlist_video).collect::<Vec<_>>()});
        for _ in 0..18 {
            nested = serde_json::json!({"contents": [nested]});
        }
        let youtube = serde_json::to_vec(&nested).unwrap();
        let soundcloud = serde_json::to_vec(&serde_json::json!({"kind": "playlist", "title": "Set", "tracks": (0..500).map(soundcloud_set_track).collect::<Vec<_>>()})).unwrap();
        thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                assert_eq!(
                    parse_innertube_playlist_page(&youtube)
                        .unwrap()
                        .tracks
                        .len(),
                    500
                );
                assert_eq!(
                    hydrate_soundcloud_set(
                        parse_soundcloud_set_json(&soundcloud).unwrap(),
                        &AtomicBool::new(false),
                        |_| panic!("full tracks"),
                        None
                    )
                    .unwrap()
                    .tracks
                    .len(),
                    500
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    use super::*;

    #[test]
    fn player_rotates_past_forbidden_streams_and_stops_after_four() {
        assert_eq!(yt_player_client_order(2), [2, 3, 0, 1]);
        assert_eq!(yt_player_client_order(99), [0, 1, 2, 3]);
        let mut rejected = 0;
        for _ in 0..4 {
            let stream =
                try_yt_player_clients(rejected, || false, |_| Some(ResolvedStream::default()))
                    .unwrap();
            let idx = stream.client_idx.unwrap();
            assert_eq!(rejected & (1 << idx), 0);
            reject_yt_client(idx, &mut rejected);
        }
        assert!(try_yt_player_clients(rejected, || false, |_| panic!()).is_none());
        assert!(try_yt_player_clients(0, || true, |_| panic!()).is_none());
    }

    #[test]
    fn web_embedded_player_payload_and_audio() {
        let clients = youtube_innertube_clients();
        let (context, ua) = &clients[3];
        assert_eq!(context["client"]["clientName"], "WEB_EMBEDDED_PLAYER");
        assert_eq!(context["client"]["clientScreen"], "EMBED");
        assert_eq!(
            context["thirdParty"]["embedUrl"],
            "https://www.youtube.com/"
        );
        let json = br#"{"playabilityStatus":{"status":"OK"},"streamingData":{"adaptiveFormats":[{"mimeType":"audio/webm","bitrate":128000,"url":"https://stream.test/audio"}]}}"#;
        let stream =
            try_yt_player_clients(7, || false, |_| parse_innertube_player_stream(json, ua))
                .unwrap();
        assert_eq!(stream.client_idx, Some(3));
        assert_eq!(stream.user_agent.as_deref(), Some(*ua));
        assert_eq!(stream.container_fmt.as_deref(), Some("matroska"));
    }

    #[test]
    fn soundcloud_disk_cache_roundtrip() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fly-sc-{}-{nonce}", std::process::id()));
        let path = dir.join("sc_client_id");
        assert_eq!(load_soundcloud_client_id_from(&path), None);
        save_soundcloud_client_id_to(&path, "Abc12345");
        assert_eq!(
            load_soundcloud_client_id_from(&path),
            Some("Abc12345".into())
        );
        let long = "Z".repeat(64);
        save_soundcloud_client_id_to(&path, &long);
        assert_eq!(load_soundcloud_client_id_from(&path), Some(long));
        std::fs::write(&path, "  Abc12345\n").unwrap();
        assert_eq!(
            load_soundcloud_client_id_from(&path),
            Some("Abc12345".into())
        );
        for bad in ["", "1234567", "abc_defg", "12345678é", &"x".repeat(65)] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(load_soundcloud_client_id_from(&path), None);
        }
        clear_soundcloud_client_id_at(&path);
        assert!(!path.exists());
        clear_soundcloud_client_id_at(&path);
        std::fs::remove_dir(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn soundcloud_cache_path_respects_nonempty_xdg_cache_home() {
        const EXPECTED: &str = "FLY_TEST_SC_CACHE_BASE";
        if let Some(base) = std::env::var_os(EXPECTED) {
            assert_eq!(
                default_soundcloud_client_id_path(),
                PathBuf::from(base).join("flyplayer/sc_client_id")
            );
            return;
        }
        for (xdg, expected) in [("/custom", "/custom"), ("", "/home/flying/.cache")] {
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", thread::current().name().unwrap()])
                .env(EXPECTED, expected)
                .env("XDG_CACHE_HOME", xdg)
                .env("HOME", "/home/flying")
                .status()
                .unwrap();
            assert!(status.success());
        }
    }

    #[test]
    fn radio_seed_prefers_youtube_track_id_then_url() {
        let mut track = Track {
            source: "YouTube".into(),
            id: "abcDEF_1234".into(),
            url: "https://youtu.be/xyzXYZ_5678".into(),
            ..Track::default()
        };
        assert_eq!(
            extract_youtube_video_id_from_track(&track),
            Some(track.id.clone())
        );
        track.source = "Local".into();
        assert_eq!(
            extract_youtube_video_id_from_track(&track).as_deref(),
            Some("xyzXYZ_5678")
        );
        track.url = "/music/local.mp3".into();
        assert_eq!(extract_youtube_video_id_from_track(&track), None);
        assert!(fetch_radio_tracks("bad", &HashSet::new()).is_err());
    }

    #[test]
    fn radio_filters_before_limiting_and_preserves_renderer_metadata() {
        let bytes = br#"{"contents":{"twoColumnWatchNextResults":{
            "playlist":{"playlist":{"contents":[
                {"playlistPanelVideoRenderer":{"videoId":"seed0000001","title":{"simpleText":"Seed"}}},
                {"playlistPanelVideoRenderer":{"videoId":"past0000001","title":{"simpleText":"Played"}}},
                {"playlistPanelVideoRenderer":{
                    "videoId":"song0000001","title":{"runs":[{"text":"First"}]},
                    "shortBylineText":{"runs":[{"text":"DJ","navigationEndpoint":{
                        "browseEndpoint":{"browseId":"UCdj","canonicalBaseUrl":"/@dj"}
                    }}]},"lengthText":{"simpleText":"2:30"}
                }}
            ]}},
            "secondaryResults":{"watchNextSecondaryResultsRenderer":{"results":[
                {"compactVideoRenderer":{"videoId":"song0000001","title":{"simpleText":"Duplicate"}}},
                {"compactVideoRenderer":{"videoId":"short","title":{"simpleText":"Invalid"}}},
                {"compactVideoRenderer":{"videoId":"soon0000001","title":{"simpleText":"Soon"},"upcomingEventData":{}}},
                {"compactVideoRenderer":{"videoId":"song0000002","title":{"simpleText":"Second"},
                    "longBylineText":{"simpleText":"Band"},"lengthText":{"simpleText":"3:05"}}},
                {"lockupViewModel":{"contentId":"soon0000002","upcomingEventData":{},
                    "metadata":{"lockupMetadataViewModel":{"title":{"content":"Future"}}}}},
                {"lockupViewModel":{"contentId":"song0000003",
                    "metadata":{"lockupMetadataViewModel":{"title":{"content":"Third"}}},
                    "contentImage":{"thumbnailViewModel":{"image":{"sources":[{"url":"https://img.test/custom"}]}}}}}
            ]}}
        }}}"#;
        let played = HashSet::from(["past0000001".to_string()]);
        let parse = |max| parse_innertube_next_tracks(bytes, "seed0000001", &played, max);
        assert!(parse(0).is_empty());
        assert_eq!(parse(2).len(), 2);
        let tracks = parse(PAGE_SIZE);
        assert_eq!(tracks.len(), 3);
        for (i, track) in tracks.iter().enumerate() {
            let id = format!("song{:07}", i + 1);
            assert_eq!(track.id, id);
            assert_eq!(track.source, "youtube");
            assert_eq!(track.url, format!("https://www.youtube.com/watch?v={id}"));
            assert_eq!(
                track.art_url,
                format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")
            );
        }
        assert_eq!(tracks[0].title, "First");
        assert_eq!(tracks[0].artist, "DJ");
        assert_eq!(tracks[0].duration, 150);
        assert_eq!(tracks[0].channel_id.as_deref(), Some("UCdj"));
        assert_eq!(
            tracks[0].channel_url.as_deref(),
            Some("https://www.youtube.com/@dj")
        );
        assert_eq!(tracks[1].artist, "Band");
        assert_eq!(tracks[1].duration, 185);
        assert_eq!(tracks[2].title, "Third");
        assert!(parse_innertube_next_tracks(b"{", "", &played, 1).is_empty());
        let deep = format!(
            "{}{}{}",
            "[".repeat(33),
            std::str::from_utf8(bytes).unwrap(),
            "]".repeat(33)
        );
        assert!(parse_innertube_next_tracks(deep.as_bytes(), "", &played, 1).is_empty());
    }

    #[test]
    fn extracts_youtube_video_ids() {
        for url in [
            "https://youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?list=PL123&v=dQw4w9WgXcQ&t=12",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "http://m.youtube.com/watch?v=dQw4w9WgXcQ#t=12",
            "https://youtu.be/dQw4w9WgXcQ?si=share",
            "https://youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/embed/dQw4w9WgXcQ?start=12",
            "  https://WWW.YOUTUBE.COM/watch?v=dQw4w9WgXcQ  ",
        ] {
            assert_eq!(
                extract_youtube_video_id(url).as_deref(),
                Some("dQw4w9WgXcQ"),
                "{url}"
            );
        }
        assert_eq!(
            extract_youtube_video_id("https://youtu.be/abC_d-Ef012").as_deref(),
            Some("abC_d-Ef012")
        );
        for url in [
            "",
            "dQw4w9WgXcQ",
            "not a URL",
            "https://youtube.com/watch?v=short",
            "https://youtube.com/watch?v=dQw4w9WgXcQextra",
            "https://youtube.com/watch?v=dQw4w9WgXc!",
            "https://youtube.com/watch?list=dQw4w9WgXcQ",
            "https://youtu.be/",
            "https://youtube.com/shorts/invalid",
            "https://youtube.com/playlist?v=dQw4w9WgXcQ",
            "https://youtube.com.evil.test/watch?v=dQw4w9WgXcQ",
            "https://youtube.com@evil.test/watch?v=dQw4w9WgXcQ",
            "ftp://youtube.com/watch?v=dQw4w9WgXcQ",
        ] {
            assert!(extract_youtube_video_id(url).is_none(), "{url}");
        }
    }

    #[test]
    fn parses_ytdlp_json_headers() {
        let stream = parse_ytdlp_print_line(concat!(
            "213.6\t",
            r#"{"uSeR-aGeNt":" Test UA ","rEfErEr":"https://youtube.com/","Accept":"*/*"}"#,
            "\thttps://stream.test/audio\r\n"
        ))
        .unwrap();
        assert_eq!(
            stream,
            ResolvedStream {
                url: "https://stream.test/audio".into(),
                user_agent: Some("Test UA".into()),
                referer: Some("https://youtube.com/".into()),
                duration_secs: Some(214),
                container_fmt: None,
                client_idx: None,
                is_live: false,
            }
        );
    }

    #[test]
    fn parses_ytdlp_plain_user_agent_and_four_fields() {
        let mut expected = ResolvedStream {
            url: "http://stream.test/audio".into(),
            user_agent: Some("Test UA".into()),
            referer: None,
            duration_secs: Some(12),
            container_fmt: None,
            client_idx: None,
            is_live: false,
        };
        assert_eq!(
            parse_ytdlp_print_line("12.4\tTest UA\thttp://stream.test/audio"),
            Some(expected.clone())
        );
        expected.referer = Some("https://youtube.com/".into());
        assert_eq!(
            parse_ytdlp_print_line("12.4\tTest UA\thttps://youtube.com/\thttp://stream.test/audio"),
            Some(expected)
        );
    }

    #[test]
    fn sanitizes_ytdlp_missing_headers_and_durations() {
        for headers in [
            "NA",
            "None",
            "",
            " nA ",
            " none ",
            r#"{"User-Agent":"NA","Referer":"None"}"#,
            r#"{"user-agent":"","referer":null}"#,
        ] {
            let stream =
                parse_ytdlp_print_line(&format!("NA\t{headers}\thttps://stream.test/audio"))
                    .unwrap();
            assert_eq!(
                stream,
                ResolvedStream {
                    url: "https://stream.test/audio".into(),
                    ..Default::default()
                }
            );
        }
        for duration in ["None", "", "-1", "NaN", "inf"] {
            let stream =
                parse_ytdlp_print_line(&format!("{duration}\tNone\tNA\thttps://stream.test/audio"))
                    .unwrap();
            assert_eq!(stream.duration_secs, None);
            assert_eq!(stream.user_agent, None);
            assert_eq!(stream.referer, None);
        }
    }

    #[test]
    fn rejects_invalid_ytdlp_print_lines() {
        for line in [
            "",
            "https://stream.test/audio",
            "12\tUA",
            "12\tUA\tNA",
            "12\tUA\t",
            "12\tUA\tftp://stream.test/audio",
            "12\tUA\tjavascript:alert(1)",
            "12\tUA\tref\thttps://stream.test/audio\textra",
        ] {
            assert!(parse_ytdlp_print_line(line).is_none(), "{line}");
        }
    }

    #[test]
    fn ranks_innertube_opus_above_aac_and_skips_unusable_formats() {
        let bytes = br#"{
            "playabilityStatus": {"status": "OK"},
            "streamingData": {"adaptiveFormats": [
                {"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"", "bitrate":256000, "url":"https://stream.test/aac"},
                {"mimeType":"audio/webm; codecs=\"opus\"", "averageBitrate":96000, "bitrate":200000, "url":"https://stream.test/low"},
                {"mimeType":"audio/webm; codecs=\"opus\"", "averageBitrate":128000, "url":"https://stream.test/opus", "approxDurationMs":"213500"},
                {"mimeType":"audio/webm", "bitrate":500000, "url":"https://stream.test/signed", "signatureCipher":"s=abc"},
                {"mimeType":"audio/webm", "bitrate":500000, "url":"https://stream.test/cipher", "cipher":"s=abc"},
                {"mimeType":"audio/webm", "bitrate":500000},
                {"mimeType":"audio/webm", "bitrate":500000, "url":"ftp://stream.test/invalid"},
                {"mimeType":"video/webm", "bitrate":500000, "url":"https://stream.test/video"}
            ]},
            "videoDetails": {"lengthSeconds":"999"}
        }"#;
        assert_eq!(
            parse_innertube_player_stream(bytes, "Player UA"),
            Some(ResolvedStream {
                url: "https://stream.test/opus".into(),
                user_agent: Some("Player UA".into()),
                referer: Some("https://www.youtube.com/".into()),
                duration_secs: Some(214),
                container_fmt: Some("matroska".into()),
                client_idx: None,
                is_live: false,
            })
        );
    }

    #[test]
    fn innertube_falls_back_to_formats_and_video_length() {
        let mut value = serde_json::json!({
            "streamingData": {"formats": [
                {"mimeType":"audio/mp4", "bitrate":64000, "url":"https://stream.test/low"},
                {"mimeType":"audio/mp4", "bitrate":128000, "url":"http://stream.test/aac"}
            ]},
            "videoDetails": {"lengthSeconds":"42"}
        });
        for adaptive in [
            Value::Null,
            serde_json::json!([]),
            serde_json::json!([{"signatureCipher":"s=abc"}]),
        ] {
            value["streamingData"]["adaptiveFormats"] = adaptive;
            let stream =
                parse_innertube_player_stream(&serde_json::to_vec(&value).unwrap(), "UA").unwrap();
            assert_eq!(stream.url, "http://stream.test/aac");
            assert_eq!(stream.duration_secs, Some(42));
        }
        for (duration, expected) in [(serde_json::json!(1499), 1), (serde_json::json!("1500"), 2)] {
            value["streamingData"]["formats"][1]["approxDurationMs"] = duration;
            assert_eq!(
                parse_innertube_player_stream(&serde_json::to_vec(&value).unwrap(), "UA")
                    .unwrap()
                    .duration_secs,
                Some(expected)
            );
        }
    }

    #[test]
    fn rejects_unplayable_or_invalid_innertube_player_responses() {
        let mut value = serde_json::json!({
            "streamingData": {"adaptiveFormats": [
                {"mimeType":"audio/webm", "url":"https://stream.test/audio"}
            ]}
        });
        for status in ["ERROR", "UNPLAYABLE", "LOGIN_REQUIRED"] {
            value["playabilityStatus"] = serde_json::json!({"status":status});
            assert!(
                parse_innertube_player_stream(&serde_json::to_vec(&value).unwrap(), "UA").is_none()
            );
        }
        for bytes in [b"".as_slice(), b"{bad json", b"null", b"{}",
            br#"{"streamingData":{"adaptiveFormats":[{"mimeType":"audio/webm","signatureCipher":"s=abc"}]}}"#,
        ] {
            assert!(parse_innertube_player_stream(bytes, "UA").is_none());
        }
    }

    #[test]
    fn resolution_rejects_empty_urls_and_stale_generations() {
        let pid = Arc::new(Mutex::new(None));
        let generation = AtomicU64::new(2);
        assert!(try_resolve_youtube_innertube(0, "dQw4w9WgXcQ", Some((&generation, 1))).is_none());
        assert!(try_resolve_youtube_innertube(0, "invalid", None).is_none());
        assert!(resolve_stream_with_generation(
            0,
            "https://youtu.be/dQw4w9WgXcQ",
            &pid,
            Some((&generation, 1))
        )
        .is_err());
        assert!(resolve_stream_via_ytdlp_with_generation(
            "https://soundcloud.com/a/b",
            &pid,
            Some((&generation, 1))
        )
        .is_err());
        assert!(resolve_stream(" ").is_err());
        assert!(resolve_stream_cancellable(" ", &pid).is_err());
        assert!(try_resolve_fast_only(" ", None).is_none());
        assert!(try_resolve_fast_only("https://example.com/audio.mp3", None).is_none());
        assert!(
            try_resolve_fast_only("https://youtu.be/dQw4w9WgXcQ", Some((&generation, 1))).is_none()
        );
        assert!(try_resolve_soundcloud_direct(
            "https://soundcloud.com/artist/track",
            Some((&generation, 1))
        )
        .is_none());
        assert_eq!(*pid.lock().unwrap(), None);
    }

    #[test]
    fn infers_container_fmt_and_skips_manifests() {
        assert_eq!(
            infer_container_fmt("audio/webm; codecs=\"opus\"", "https://x/a"),
            Some("matroska".into())
        );
        assert_eq!(
            infer_container_fmt("webm", "https://x/a"),
            Some("matroska".into())
        );
        assert_eq!(
            infer_container_fmt("mkv", "https://x/a"),
            Some("matroska".into())
        );
        assert_eq!(
            infer_container_fmt("matroska", "https://x/a"),
            Some("matroska".into())
        );
        for itag in ["251", "250", "249"] {
            assert_eq!(
                infer_container_fmt(
                    "",
                    &format!("https://gv.test/videoplayback?itag={itag}&x=1")
                ),
                Some("matroska".into())
            );
        }
        assert_eq!(
            infer_container_fmt("audio/mp4; codecs=\"mp4a.40.2\"", "https://x/a"),
            Some("mp4".into())
        );
        assert_eq!(
            infer_container_fmt("m4a", "https://x/a"),
            Some("mp4".into())
        );
        assert_eq!(
            infer_container_fmt("mp4", "https://x/a"),
            Some("mp4".into())
        );
        for itag in ["140", "139", "141"] {
            assert_eq!(
                infer_container_fmt(
                    "",
                    &format!("https://gv.test/videoplayback?a=1&itag={itag}")
                ),
                Some("mp4".into())
            );
        }
        assert_eq!(
            infer_container_fmt("audio/mpeg", "https://x/a"),
            Some("mp3".into())
        );
        assert_eq!(
            infer_container_fmt("mp3", "https://x/a"),
            Some("mp3".into())
        );
        assert_eq!(
            infer_container_fmt("", "https://x/song.mp3?token=1"),
            Some("mp3".into())
        );
        assert_eq!(
            infer_container_fmt("audio/ogg; codecs=opus", "https://x/a"),
            Some("ogg".into())
        );
        assert_eq!(
            infer_container_fmt("oga", "https://x/a"),
            Some("ogg".into())
        );
        assert_eq!(
            infer_container_fmt("opus", "https://x/a"),
            Some("ogg".into())
        );
        assert_eq!(
            infer_container_fmt("application/vnd.apple.mpegurl", "https://x/a"),
            None
        );
        assert_eq!(
            infer_container_fmt("mp3", "https://x/stream.m3u8?foo=bar"),
            None
        );
        assert_eq!(infer_container_fmt("mp4", "https://x/manifest.mpd"), None);
        assert_eq!(infer_container_fmt("hls", "https://x/a.mp3"), None);
        assert_eq!(
            infer_container_fmt("NA", "https://x/videoplayback?itag=999"),
            None
        );
    }

    #[test]
    fn youtube_innertube_clients_has_four_clients_in_order() {
        let clients = youtube_innertube_clients();
        assert_eq!(clients.len(), 4);
        assert_eq!(
            clients[0]
                .0
                .pointer("/client/clientName")
                .and_then(Value::as_str),
            Some("ANDROID_VR")
        );
        assert_eq!(
            clients[1]
                .0
                .pointer("/client/clientName")
                .and_then(Value::as_str),
            Some("IOS")
        );
        assert_eq!(clients[2].0["client"]["clientName"], "VISIONOS");
        assert_eq!(clients[2].0["client"]["clientVersion"], "1.02");
        assert_eq!(clients[2].0["client"]["userAgent"], clients[2].1);
        assert!(clients[2].0.get("thirdParty").is_none());
        assert!(!clients[2].1.is_empty());
    }

    #[test]
    fn alternate_excludes_failed_id_even_with_another_url() {
        let original = Track {
            title: "Song".into(),
            artist: "Artist".into(),
            duration: 188,
            url: "https://youtu.be/nOpZj9AdAoQ".into(),
            ..Default::default()
        };
        let mut other = original.clone();
        other.url = "https://www.youtube.com/watch?v=nOpZj9AdAoQ".into();
        assert!(select_alternate(&original, vec![other.clone()]).is_none());
        other.url = "https://youtu.be/abcdefghijk".into();
        assert_eq!(
            select_alternate(&original, vec![other.clone()]),
            Some(other.url.clone())
        );
        other.artist = "Other ArtistName".into();
        assert!(select_alternate(&original, vec![other.clone()]).is_none());
        let mut ambiguous = original.clone();
        ambiguous.title = "The Artist".into();
        other.title = ambiguous.title.clone();
        assert!(select_alternate(&ambiguous, vec![other.clone()]).is_none());
        other.title = "Artist - Song".into();
        assert!(select_alternate(&original, vec![other.clone()]).is_some());
        other.duration += 16;
        assert!(select_alternate(&original, vec![other]).is_none());
        assert_eq!(original.url, "https://youtu.be/nOpZj9AdAoQ");
    }

    #[test]
    fn vision_player_uses_watch_context_and_content_checks() {
        let body: Value = serde_json::from_str(&player_body(
            &youtube_innertube_clients()[2].0,
            "nOpZj9AdAoQ",
        ))
        .unwrap();
        assert_eq!(body["videoId"], "nOpZj9AdAoQ");
        assert_eq!(body["contentCheckOk"], true);
        assert_eq!(body["racyCheckOk"], true);
        assert_eq!(
            watch_visitor(r#"cfg({"VISITOR_DATA":"abc%3D","x":1})"#).as_deref(),
            Some("abc%3D")
        );
        assert!(watch_visitor(r#"{"VISITOR_DATA":"a\nb"}"#).is_none());
        assert!(watch_visitor("").is_none());
    }

    #[test]
    fn ytdlp_resolve_args_adds_extractor_args_for_youtube_only() {
        let yt = build_ytdlp_resolve_args("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert!(yt.contains(&"--no-cache-dir"));
        let idx = yt
            .iter()
            .position(|a| *a == "--extractor-args")
            .expect("missing --extractor-args");
        assert_eq!(
            yt.get(idx + 1),
            Some(&"youtube:player_client=visionos,default")
        );
        assert!(yt.contains(
            &"%(is_live)s\t%(duration)s\t%(http_headers)j\t%(referer)s\t%(ext)s\t%(url)s"
        ));

        let sc = build_ytdlp_resolve_args("https://soundcloud.com/artist/track");
        assert!(!sc.contains(&"--extractor-args"));
        for args in [yt, sc] {
            let format = args.iter().position(|arg| *arg == "-f").unwrap();
            assert!(args[format + 1].ends_with("/best"));
        }
    }

    #[test]
    fn parses_ytdlp_five_field_line_with_ext() {
        let stream = parse_ytdlp_print_line(
            "180.2\t{\"User-Agent\":\"UA\"}\thttps://www.youtube.com/\twebm\thttps://stream.test/audio",
        )
        .unwrap();
        assert_eq!(stream.duration_secs, Some(180));
        assert_eq!(stream.user_agent.as_deref(), Some("UA"));
        assert_eq!(stream.referer.as_deref(), Some("https://www.youtube.com/"));
        assert_eq!(stream.container_fmt.as_deref(), Some("matroska"));

        let hls =
            parse_ytdlp_print_line("90\tNA\tNA\tm3u8\thttps://stream.test/index.m3u8").unwrap();
        assert_eq!(hls.container_fmt, None);
    }

    #[test]
    fn detects_soundcloud_track_urls() {
        assert!(is_soundcloud_track_url(
            "https://soundcloud.com/artist/my-track"
        ));
        assert!(is_soundcloud_track_url(
            "https://www.soundcloud.com/artist/track?in=artist/sets/foo"
        ));
        assert!(is_soundcloud_track_url(
            "https://m.soundcloud.com/artist/track/"
        ));
        for rejected in [
            "https://soundcloud.com/artist/sets/playlist",
            "https://soundcloud.com/artist/sets",
            "https://soundcloud.com/artist/likes",
            "https://soundcloud.com/artist/reposts",
            "https://soundcloud.com/search/tracks",
            "https://soundcloud.com/search",
            "https://soundcloud.com/discover",
            "https://soundcloud.com/artist",
            "https://on.soundcloud.com/short",
            "https://youtube.com/artist/track",
            "ftp://soundcloud.com/artist/track",
        ] {
            assert!(!is_soundcloud_track_url(rejected), "{rejected}");
        }
    }

    #[test]
    fn full_hls_beats_progressive_preview() {
        let track = serde_json::json!({"media": {"transcodings": [
            {"url":"https://sc.test/preview/audio", "format":{"protocol":"progressive"}},
            {"url":"https://sc.test/sample", "snipped":true, "format":{"protocol":"progressive"}},
            {"url":"https://sc.test/full", "format":{"protocol":"hls"}}
        ]}});
        assert_eq!(
            select_soundcloud_transcoding(&track).unwrap().0,
            "https://sc.test/full"
        );
    }

    #[test]
    fn live_requires_explicit_metadata() {
        for (flag, live) in [("True", true), ("NA", false), ("False", false)] {
            let line = format!("{flag}\tNA\tNA\tNA\twebm\thttps://example.test/a");
            assert_eq!(parse_ytdlp_print_line(&line).unwrap().is_live, live);
        }
    }

    #[test]
    fn parses_soundcloud_html_js_and_transcodings() {
        let html = r#"
            <html><head>
            <script src="https://example.com/other.js"></script>
            <script crossorigin src="https://a-v2.sndcdn.com/assets/0-11111111.js"></script>
            <script crossorigin src='https://a-v2.sndcdn.com/assets/50-22222222.js?v=1'></script>
            <script crossorigin src="https://a-v2.sndcdn.com/assets/0-11111111.js"></script>
            </head></html>
        "#;
        assert_eq!(
            extract_soundcloud_script_urls(html),
            vec![
                "https://a-v2.sndcdn.com/assets/0-11111111.js",
                "https://a-v2.sndcdn.com/assets/50-22222222.js?v=1",
            ]
        );
        assert_eq!(
            extract_soundcloud_client_id(r#"foo,client_id:"AbCdEf0123456789GhIjKlMnOpQrStUv",bar"#),
            Some("AbCdEf0123456789GhIjKlMnOpQrStUv".into())
        );
        assert_eq!(
            extract_soundcloud_client_id("x?client_id=ZyXwVu9876543210abcd&fmt=json"),
            Some("ZyXwVu9876543210abcd".into())
        );
        assert_eq!(extract_soundcloud_client_id("client_id: e"), None);

        let track_json = serde_json::json!({
            "duration": 213600,
            "media": {
                "transcodings": [
                    {
                        "url": "https://api-v2.soundcloud.com/media/1/stream/hls",
                        "snipped": false,
                        "format": {"protocol": "hls", "mime_type": "audio/mpeg"}
                    },
                    {
                        "url": "https://api-v2.soundcloud.com/media/1/stream/progressive",
                        "snipped": false,
                        "format": {"protocol": "progressive", "mime_type": "audio/mpeg"}
                    },
                    {
                        "url": "https://api-v2.soundcloud.com/media/1/stream/encrypted",
                        "snipped": false,
                        "format": {"protocol": "ctr-encrypted-hls", "mime_type": "audio/mp4"}
                    }
                ]
            }
        });
        assert_eq!(
            select_soundcloud_transcoding(&track_json),
            Some((
                "https://api-v2.soundcloud.com/media/1/stream/progressive".into(),
                Some("mp3".into()),
                Some(214),
            ))
        );

        let hls_only = serde_json::json!({
            "duration": 10000,
            "media": {
                "transcodings": [
                    {
                        "url": "https://api-v2.soundcloud.com/media/2/stream/hls",
                        "snipped": false,
                        "format": {"protocol": "hls", "mime_type": "audio/mpeg"}
                    }
                ]
            }
        });
        assert_eq!(
            select_soundcloud_transcoding(&hls_only),
            Some((
                "https://api-v2.soundcloud.com/media/2/stream/hls".into(),
                None,
                Some(10),
            ))
        );

        assert_eq!(
            parse_soundcloud_stream_url_json(br#"{"url":"https://cf-media.sndcdn.com/track.mp3"}"#),
            Some("https://cf-media.sndcdn.com/track.mp3".into())
        );
        assert_eq!(
            parse_soundcloud_stream_url_json(br#"{"url":"ftp://bad"}"#),
            None
        );
        assert_eq!(parse_soundcloud_stream_url_json(br#"{}"#), None);
    }

    #[test]
    fn parses_youtube_flat_playlist_entry_with_fallback_url() {
        let line = r#"{
            "id": "dQw4w9WgXcQ",
            "title": "Never Gonna Give You Up",
            "channel": "Rick Astley",
            "duration": 213.4,
            "thumbnails": [
                {"url": "https://i.ytimg.com/vi/dQw4w9WgXcQ/default.jpg", "width": 120, "height": 90},
                {"url": "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg", "width": 480, "height": 360}
            ]
        }"#;

        let track = parse_track_json(line, "YouTube").expect("should parse YouTube track");
        assert_eq!(track.id, "dQw4w9WgXcQ");
        assert_eq!(track.title, "Never Gonna Give You Up");
        assert_eq!(track.artist, "Rick Astley");
        assert_eq!(track.url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(
            track.art_url,
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"
        );
        assert_eq!(track.duration, 213);
        assert_eq!(track.source, "YouTube");
    }

    #[test]
    fn parses_soundcloud_entry_with_artists_array_and_track_field() {
        let line = r#"{
            "id": 987654321,
            "track": "Midnight Drift",
            "artists": ["Synth Artist", "Guest"],
            "webpage_url": "https://soundcloud.com/synth-artist/midnight-drift",
            "thumbnail": "https://i1.sndcdn.com/artworks-0001-t500x500.jpg",
            "duration": 184.7
        }"#;

        let track = parse_track_json(line, "SoundCloud").expect("should parse SoundCloud track");
        assert_eq!(track.id, "987654321");
        assert_eq!(track.title, "Midnight Drift");
        assert_eq!(track.artist, "Synth Artist, Guest");
        assert_eq!(
            track.url,
            "https://soundcloud.com/synth-artist/midnight-drift"
        );
        assert_eq!(
            track.art_url,
            "https://i1.sndcdn.com/artworks-0001-t500x500.jpg"
        );
        assert_eq!(track.duration, 185);
        assert_eq!(track.source, "SoundCloud");
    }

    #[test]
    fn rejects_invalid_or_incomplete_json() {
        assert!(parse_track_json("", "YouTube").is_none());
        assert!(parse_track_json("{bad json", "YouTube").is_none());
        assert!(parse_track_json(r#"{"id":"abc"}"#, "YouTube").is_none());
        assert!(parse_track_json(r#"{"title":"No URL"}"#, "SoundCloud").is_none());
    }

    #[test]
    fn formats_yt_dlp_errors_cleanly() {
        let stderr = "WARNING: something minor\nERROR: [youtube] xyz: Video unavailable\n";
        assert_eq!(
            format_yt_dlp_error(Some(1), stderr),
            "[youtube] xyz: Video unavailable"
        );
        assert_eq!(
            format_yt_dlp_error(Some(2), "   \n "),
            "yt-dlp exited with code 2"
        );
        assert_eq!(format_yt_dlp_error(None, ""), "yt-dlp failed");
    }

    #[test]
    fn parses_long_mixtape_with_punctuation_title() {
        let line = r#"{
            "_type": "url",
            "ie_key": "Youtube",
            "id": "FvTaY10w2dQ",
            "url": "https://www.youtube.com/watch?v=FvTaY10w2dQ",
            "webpage_url": "https://www.youtube.com/watch?v=FvTaY10w2dQ",
            "title": "Late 90's/00's Doujin to Breeze in the Sun (Mixtape #5)",
            "duration": 4103,
            "channel": "Yuri 2356",
            "thumbnails": [
                {"url": "https://i.ytimg.com/vi/FvTaY10w2dQ/hq720.jpg?sqp=1", "width": 360, "height": 202},
                {"url": "https://i.ytimg.com/vi/FvTaY10w2dQ/hq720.jpg?sqp=2", "width": 720, "height": 404}
            ]
        }"#;

        let track = parse_track_json(line, "YouTube").expect("should parse mixtape track");
        assert_eq!(track.id, "FvTaY10w2dQ");
        assert_eq!(
            track.title,
            "Late 90's/00's Doujin to Breeze in the Sun (Mixtape #5)"
        );
        assert_eq!(track.artist, "Yuri 2356");
        assert_eq!(track.duration, 4103);
        assert_eq!(track.url, "https://www.youtube.com/watch?v=FvTaY10w2dQ");
        assert_eq!(
            track.art_url,
            "https://i.ytimg.com/vi/FvTaY10w2dQ/hq720.jpg?sqp=2"
        );
    }

    #[test]
    fn builds_search_targets_and_youtube_fallbacks() {
        assert_eq!(
            build_search_target("Late 90's/00's Doujin", SourceMode::YouTube, 20),
            "ytsearch20:Late 90's/00's Doujin"
        );
        assert_eq!(
            build_search_target("ambient", SourceMode::SoundCloud, 20),
            "scsearch20:ambient"
        );
        assert_eq!(
            build_search_target(
                "https://www.youtube.com/watch?v=FvTaY10w2dQ",
                SourceMode::YouTube,
                20
            ),
            "https://www.youtube.com/watch?v=FvTaY10w2dQ"
        );

        assert_eq!(
            normalize_youtube_fallback_query(
                "Late 90's/00's Doujin to Breeze in the Sun (Mixtape #5)"
            ),
            "Late 90s 00s Doujin to Breeze in the Sun Mixtape 5"
        );
        assert_eq!(
            normalize_youtube_fallback_query("A\u{2019}s [test] {x} | y: z; \"q\", `a`\\b"),
            "As test x y z q a b"
        );

        assert_eq!(
            build_youtube_music_search_url(
                "Late 90's/00's Doujin to Breeze in the Sun (Mixtape #5)"
            ),
            "https://music.youtube.com/search?q=Late%2090%27s%2F00%27s%20Doujin%20to%20Breeze%20in%20the%20Sun%20%28Mixtape%20%235%29"
        );
    }

    #[test]
    fn parses_youtube_music_flat_entry_and_rejects_non_playable_entries() {
        let ytm_track = r#"{
            "_type": "url",
            "ie_key": "Youtube",
            "id": "27YN8upuSJU",
            "title": "Doujin Pop Compilation .feat Sol Snow",
            "url": "https://music.youtube.com/watch?v=27YN8upuSJU",
            "webpage_url": "https://music.youtube.com/watch?v=27YN8upuSJU",
            "duration": null
        }"#;
        let parsed = parse_track_json(ytm_track, "YouTube").expect("should parse YTM track");
        assert_eq!(parsed.id, "27YN8upuSJU");
        assert_eq!(parsed.duration, 0);
        assert_eq!(parsed.url, "https://music.youtube.com/watch?v=27YN8upuSJU");
        assert_eq!(
            parsed.art_url,
            "https://i.ytimg.com/vi/27YN8upuSJU/hqdefault.jpg"
        );

        let ytm_browse_tab = r#"{
            "_type": "url",
            "ie_key": "YoutubeTab",
            "id": "MPREb_2ptK6E4g82d",
            "title": "Some Album",
            "url": "https://music.youtube.com/browse/MPREb_2ptK6E4g82d"
        }"#;
        assert!(parse_track_json(ytm_browse_tab, "YouTube").is_none());

        let browse_url_only = r#"{
            "_type": "url",
            "ie_key": "Youtube",
            "id": "MPREb_2ptK6E4g82d",
            "title": "Some Browse Item",
            "url": "https://music.youtube.com/browse/MPREb_2ptK6E4g82d"
        }"#;
        assert!(parse_track_json(browse_url_only, "YouTube").is_none());

        let channel_url = r#"{
            "_type": "url",
            "ie_key": "Youtube",
            "id": "UCZkz7jVqUYVH70JpKcj896Q",
            "title": "Yuri 2356",
            "url": "https://www.youtube.com/@Yuri_2356"
        }"#;
        assert!(parse_track_json(channel_url, "YouTube").is_none());

        let playlist_entry = r#"{
            "_type": "playlist",
            "id": "PL1234567890",
            "title": "Mixtape Playlist",
            "url": "https://www.youtube.com/playlist?list=PL1234567890"
        }"#;
        assert!(parse_track_json(playlist_entry, "YouTube").is_none());

        let multi_video_no_watch = r#"{
            "_type": "multi_video",
            "id": "UC1234567890",
            "title": "Channel Multi Video",
            "url": "https://www.youtube.com/channel/UC1234567890"
        }"#;
        assert!(parse_track_json(multi_video_no_watch, "YouTube").is_none());
    }

    #[test]
    fn normalizes_cache_queries_ascii_only() {
        assert_eq!(
            normalize_cache_query("  Lo-Fi   BEATS\t\n עברית  "),
            "lo-fi beats עברית"
        );
        assert_eq!(normalize_cache_query("ÄÖÜ ABC"), "ÄÖÜ abc");
        assert_eq!(normalize_cache_query("   "), "");
        let url = "HTTPS://example.test/AbC?v=XyZ";
        assert_eq!(normalize_cache_query(&format!("  {url}  ")), url);
        assert_ne!(
            normalize_cache_query(url),
            normalize_cache_query(&url.to_lowercase())
        );
        assert_ne!(
            normalize_cache_query("https://x/A"),
            normalize_cache_query("https://x/a")
        );
    }

    #[test]
    fn detects_rtl_direction_from_first_strong_char() {
        assert!(is_rtl_text("עומר אדם 2025"));
        assert!(is_rtl_text("🔥 עומר אדם"));
        assert!(is_rtl_text("مرحبا 123"));
        assert!(!is_rtl_text("Daft Punk"));
        assert!(!is_rtl_text("🔥 123 !!!"));
        assert!(!is_rtl_text("Привет"));
        assert!(!is_rtl_text(""));
        assert!(is_rtl_track("", "עומר אדם"));
        assert!(is_rtl_track("🔥 עומר אדם", "Omer Adam"));
        assert!(!is_rtl_track("Daft Punk", "דאפט פאנק"));
        assert!(!is_rtl_track("", ""));
    }

    #[test]
    fn parses_duration_labels() {
        assert_eq!(parse_duration_text("3:45"), 225);
        assert_eq!(parse_duration_text("1:02:03"), 3723);
        assert_eq!(parse_duration_text("0:07"), 7);
        assert_eq!(parse_duration_text("42"), 42);
        assert_eq!(parse_duration_text("LIVE"), 0);
        assert_eq!(parse_duration_text(""), 0);
    }

    #[test]
    fn parses_innertube_page_one_and_rejects_non_video_items() {
        let json = r#"{
            "contents": {
                "twoColumnSearchResultsRenderer": {
                    "primaryContents": {
                        "sectionListRenderer": {
                            "contents": [
                                {
                                    "itemSectionRenderer": {
                                        "contents": [
                                            {
                                                "videoRenderer": {
                                                    "videoId": "dQw4w9WgXcQ",
                                                    "title": {"runs": [{"text": "Never "}, {"text": "Gonna"}]},
                                                    "ownerText": {"runs": [{"text": "Rick Astley"}]},
                                                    "lengthText": {"simpleText": "3:45"}
                                                }
                                            },
                                            {"channelRenderer": {"channelId": "UC1234567890"}},
                                            {"playlistRenderer": {"playlistId": "PL123"}},
                                            {"reelShelfRenderer": {}},
                                            {"lockupViewModel": {}},
                                            {"gridShelfViewModel": {}},
                                            {"shelfRenderer": {}},
                                            {"adSlotRenderer": {}},
                                            {
                                                "videoRenderer": {
                                                    "videoId": "upcoming001",
                                                    "title": {"simpleText": "Upcoming"},
                                                    "upcomingEventData": {}
                                                }
                                            },
                                            {
                                                "videoRenderer": {
                                                    "videoId": "dQw4w9WgXcQ",
                                                    "title": {"simpleText": "Duplicate"}
                                                }
                                            },
                                            {
                                                "continuationItemRenderer": {
                                                    "continuationEndpoint": {
                                                        "continuationCommand": {"token": "NEXT_TOKEN"}
                                                    }
                                                }
                                            }
                                        ]
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        }"#;

        let (tracks, next_token) =
            parse_innertube_search_json(json.as_bytes(), PAGE_SIZE).expect("valid page");
        assert_eq!(tracks.len(), 1);
        let track = &tracks[0];
        assert_eq!(track.id, "dQw4w9WgXcQ");
        assert_eq!(track.title, "Never Gonna");
        assert_eq!(track.artist, "Rick Astley");
        assert_eq!(track.duration, 225);
        assert_eq!(track.url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(
            track.art_url,
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"
        );
        assert_eq!(track.source, "YouTube");
        assert_eq!(next_token.as_deref(), Some("NEXT_TOKEN"));
    }

    #[test]
    fn parses_innertube_emoji_hebrew_and_missing_durations() {
        let json = r#"{
            "contents": {
                "twoColumnSearchResultsRenderer": {
                    "primaryContents": {
                        "sectionListRenderer": {
                            "contents": [
                                {
                                    "itemSectionRenderer": {
                                        "contents": [
                                            {
                                                "videoRenderer": {
                                                    "videoId": "heb12345678",
                                                    "title": {"runs": [{"text": "🔥 "}, {"text": "עומר אדם"}]},
                                                    "longBylineText": {"runs": [{"text": "Omer Adam"}]},
                                                    "lengthText": {"simpleText": "1:02:03"}
                                                }
                                            },
                                            {
                                                "videoRenderer": {
                                                    "videoId": "nodur123456",
                                                    "title": {"simpleText": "No Duration"},
                                                    "shortBylineText": {"runs": [{"text": "Somebody"}]}
                                                }
                                            },
                                            {
                                                "videoRenderer": {
                                                    "videoId": "badid",
                                                    "title": {"simpleText": "Bad Id"}
                                                }
                                            }
                                        ]
                                    }
                                }
                            ],
                            "continuations": [
                                {"nextContinuationData": {"continuation": "TOKEN2"}}
                            ]
                        }
                    }
                }
            }
        }"#;

        let (tracks, next_token) =
            parse_innertube_search_json(json.as_bytes(), PAGE_SIZE).expect("valid page");
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].title, "🔥 עומר אדם");
        assert_eq!(tracks[0].artist, "Omer Adam");
        assert_eq!(tracks[0].duration, 3723);
        assert_eq!(tracks[1].title, "No Duration");
        assert_eq!(tracks[1].artist, "Somebody");
        assert_eq!(tracks[1].duration, 0);
        assert_eq!(next_token.as_deref(), Some("TOKEN2"));
    }

    #[test]
    fn parses_innertube_continuation_response() {
        let json = r#"{
            "onResponseReceivedCommands": [
                {
                    "appendContinuationItemsAction": {
                        "continuationItems": [
                            {
                                "itemSectionRenderer": {
                                    "contents": [
                                        {
                                            "videoRenderer": {
                                                "videoId": "cont1234567",
                                                "title": {"simpleText": "Continued"},
                                                "ownerText": {"runs": [{"text": "Artist"}]},
                                                "lengthText": {"runs": [{"text": "4:05"}]}
                                            }
                                        }
                                    ]
                                }
                            },
                            {
                                "continuationItemRenderer": {
                                    "continuationEndpoint": {
                                        "continuationCommand": {"token": "CONT_NEXT"}
                                    }
                                }
                            }
                        ]
                    }
                }
            ]
        }"#;

        let (tracks, next_token) =
            parse_innertube_search_json(json.as_bytes(), PAGE_SIZE).expect("valid continuation");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "cont1234567");
        assert_eq!(tracks[0].title, "Continued");
        assert_eq!(tracks[0].artist, "Artist");
        assert_eq!(tracks[0].duration, 245);
        assert_eq!(next_token.as_deref(), Some("CONT_NEXT"));
    }

    #[test]
    fn extracts_yt_initial_data_with_escaped_strings() {
        let html = r#"<script>var ytInitialData = {"a":"escaped \" quote and } brace","b":{"c":[1,2]},"d":"\\{ still text \\}"};</script>"#;
        let json = extract_yt_initial_data_json(html).expect("should find initial data");
        assert_eq!(
            json,
            r#"{"a":"escaped \" quote and } brace","b":{"c":[1,2]},"d":"\\{ still text \\}"}"#
        );

        let window_form = r#"<script>window["ytInitialData"] = {"x":1};</script>"#;
        assert_eq!(
            extract_yt_initial_data_json(window_form),
            Some(r#"{"x":1}"#)
        );

        assert!(extract_yt_initial_data_json("<html></html>").is_none());
        assert!(extract_yt_initial_data_json("ytInitialData = nope").is_none());
        assert!(extract_yt_initial_data_json(r#"var ytInitialData = {"a":"#).is_none());
    }

    #[test]
    fn malformed_and_empty_innertube_json_falls_back() {
        assert!(parse_innertube_search_json(b"", PAGE_SIZE).is_none());
        assert!(parse_innertube_search_json(b"{not json", PAGE_SIZE).is_none());
        assert!(parse_innertube_search_json(br#"{"contents":{}}"#, PAGE_SIZE).is_none());
        assert!(parse_innertube_search_json(br#"{"contents":{"twoColumnSearchResultsRenderer":{"primaryContents":{"sectionListRenderer":{"contents":[{"itemSectionRenderer":{"contents":[{"channelRenderer":{}}]}}]}}}}}"#, PAGE_SIZE).is_none());
    }

    #[test]
    fn extracts_yt_initial_data_from_raw_bytes_with_invalid_utf8_outside_json() {
        let mut raw = b"<html>\xff\xfe<script>var ytInitialData = ".to_vec();
        raw.extend_from_slice(br#"{"x":1,"y":"ok"};</script>"#);
        assert_eq!(
            extract_yt_initial_data_json_bytes(&raw),
            Some(br#"{"x":1,"y":"ok"}"#.as_slice())
        );
    }

    #[cfg(unix)]
    #[test]
    fn stderr_drainer_prevents_deadlock_and_caps_retained_bytes() {
        let mut child = Command::new("sh")
            .args(["-c", "head -c 131072 /dev/zero | tr '\\0' e >&2; echo done"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let err_thread = thread::spawn(move || {
            crate::audio_ffmpeg::read_capped_and_drain(stderr, STDERR_CAP).unwrap()
        });
        let lines: Vec<_> = BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .collect();
        let err_bytes = err_thread.join().unwrap();
        let status = child.wait().unwrap();
        assert!(status.success());
        assert_eq!(lines, vec!["done"]);
        assert_eq!(err_bytes.len(), STDERR_CAP);
    }

    #[test]
    fn extracts_youtube_channel_id_and_url_from_video_renderer_and_track_json() {
        let json = r#"{
            "contents": {
                "twoColumnSearchResultsRenderer": {
                    "primaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "itemSectionRenderer": {
                                    "contents": [
                                        {
                                            "videoRenderer": {
                                                "videoId": "abcDEF_1234",
                                                "title": {"simpleText": "Track A"},
                                                "ownerText": {
                                                    "runs": [{
                                                        "text": "Artist A",
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "UCartistA123",
                                                                "canonicalBaseUrl": "/@ArtistA"
                                                            }
                                                        }
                                                    }]
                                                },
                                                "lengthText": {"simpleText": "3:15"}
                                            }
                                        },
                                        {
                                            "videoRenderer": {
                                                "videoId": "xyzXYZ_5678",
                                                "title": {"simpleText": "Track B"},
                                                "longBylineText": {
                                                    "runs": [{
                                                        "text": "Artist B",
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "UCartistB456"
                                                            }
                                                        }
                                                    }]
                                                }
                                            }
                                        }
                                    ]
                                }
                            }]
                        }
                    }
                }
            }
        }"#;
        let (tracks, _) = parse_innertube_search_json(json.as_bytes(), PAGE_SIZE).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].channel_id.as_deref(), Some("UCartistA123"));
        assert_eq!(
            tracks[0].channel_url.as_deref(),
            Some("https://www.youtube.com/@ArtistA")
        );
        assert_eq!(tracks[1].channel_id.as_deref(), Some("UCartistB456"));
        assert_eq!(
            tracks[1].channel_url.as_deref(),
            Some("https://www.youtube.com/channel/UCartistB456")
        );

        let yt_line = r#"{"id":"abcDEF_1234","title":"T","uploader":"U","channel_id":"UC999","uploader_url":"https://www.youtube.com/@u","duration":100}"#;
        let yt_track = parse_track_json(yt_line, "YouTube").unwrap();
        assert_eq!(yt_track.channel_id.as_deref(), Some("UC999"));
        assert_eq!(
            yt_track.channel_url.as_deref(),
            Some("https://www.youtube.com/@u")
        );

        let sc_line = r#"{"id":"42","title":"SC Song","uploader":"SC Artist","webpage_url":"https://soundcloud.com/sc-artist/sc-song","uploader_id":"998877","uploader_url":"https://soundcloud.com/sc-artist","duration":123.4}"#;
        let sc_track = parse_track_json(sc_line, "SoundCloud").unwrap();
        assert_eq!(sc_track.channel_id.as_deref(), Some("998877"));
        assert_eq!(
            sc_track.channel_url.as_deref(),
            Some("https://soundcloud.com/sc-artist")
        );
    }

    #[test]
    fn parses_innertube_browse_grid_rich_and_playlist_renderers() {
        let json = r#"{
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "richGridRenderer": {
                                    "contents": [
                                        {
                                            "richItemRenderer": {
                                                "content": {
                                                    "videoRenderer": {
                                                        "videoId": "vid11111111",
                                                        "title": {"runs": [{"text": "Rich One"}]},
                                                        "lengthText": {"simpleText": "2:30"}
                                                    }
                                                }
                                            }
                                        },
                                        {
                                            "gridVideoRenderer": {
                                                "videoId": "vid22222222",
                                                "title": {"simpleText": "Grid Two"},
                                                "thumbnailOverlays": [{
                                                    "thumbnailOverlayTimeStatusRenderer": {
                                                        "text": {"simpleText": "4:00"}
                                                    }
                                                }]
                                            }
                                        },
                                        {
                                            "playlistVideoRenderer": {
                                                "videoId": "vid33333333",
                                                "title": {"simpleText": "Playlist Three"},
                                                "ownerText": {"runs": [{"text": "Override Artist"}]}
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        }"#;
        let tracks = parse_innertube_browse_json(
            json.as_bytes(),
            MAX_ARTIST_TRACKS,
            "Channel Name",
            Some("UCfallback"),
            Some("https://www.youtube.com/@ChannelName"),
        );
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].id, "vid11111111");
        assert_eq!(tracks[0].artist, "Channel Name");
        assert_eq!(tracks[0].duration, 150);
        assert_eq!(tracks[0].channel_id.as_deref(), Some("UCfallback"));
        assert_eq!(
            tracks[0].channel_url.as_deref(),
            Some("https://www.youtube.com/@ChannelName")
        );
        assert_eq!(tracks[1].id, "vid22222222");
        assert_eq!(tracks[1].duration, 240);
        assert_eq!(tracks[2].id, "vid33333333");
        assert_eq!(tracks[2].artist, "Override Artist");
    }

    #[test]
    fn parses_soundcloud_search_and_user_tracks_json() {
        let search_json = r#"{
            "collection": [
                {
                    "kind": "track",
                    "id": 1001,
                    "title": "Cloud One",
                    "permalink_url": "https://soundcloud.com/dj/cloud-one",
                    "artwork_url": "https://i1.sndcdn.com/art.jpg",
                    "duration": 185400,
                    "user": {
                        "id": 777,
                        "username": "DJ Cloud",
                        "permalink_url": "https://soundcloud.com/dj",
                        "avatar_url": "https://i1.sndcdn.com/avatar.jpg"
                    }
                },
                {
                    "kind": "playlist",
                    "id": 2002,
                    "title": "Skip Playlist",
                    "permalink_url": "https://soundcloud.com/dj/sets/skip"
                },
                {
                    "kind": "track",
                    "id": 1003,
                    "title": "Cloud Two",
                    "permalink_url": "https://soundcloud.com/dj/cloud-two",
                    "duration": 90000,
                    "user": {
                        "id": 777,
                        "username": "DJ Cloud",
                        "permalink_url": "https://soundcloud.com/dj",
                        "avatar_url": "https://i1.sndcdn.com/avatar.jpg"
                    }
                }
            ],
            "next_href": "https://api-v2.soundcloud.com/search/tracks?offset=20"
        }"#;
        let (tracks, next_href) = parse_soundcloud_tracks_json(search_json.as_bytes(), PAGE_SIZE);
        assert_eq!(
            next_href.as_deref(),
            Some("https://api-v2.soundcloud.com/search/tracks?offset=20")
        );
        assert_eq!(
            append_soundcloud_client_id(next_href.as_deref().unwrap(), "abc123"),
            "https://api-v2.soundcloud.com/search/tracks?offset=20&client_id=abc123"
        );
        assert_eq!(
            append_soundcloud_client_id(
                "https://api-v2.soundcloud.com/search/tracks?client_id=old&offset=20",
                "abc123"
            ),
            "https://api-v2.soundcloud.com/search/tracks?offset=20&client_id=abc123"
        );
        assert!(!is_valid_soundcloud_next_href("https://evil.example/steal"));
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, "1001");
        assert_eq!(tracks[0].title, "Cloud One");
        assert_eq!(tracks[0].artist, "DJ Cloud");
        assert_eq!(tracks[0].duration, 185);
        assert_eq!(tracks[0].art_url, "https://i1.sndcdn.com/art.jpg");
        assert_eq!(tracks[0].source, "SoundCloud");
        assert_eq!(tracks[0].channel_id.as_deref(), Some("777"));
        assert_eq!(
            tracks[0].channel_url.as_deref(),
            Some("https://soundcloud.com/dj")
        );
        assert_eq!(tracks[1].art_url, "https://i1.sndcdn.com/avatar.jpg");

        let bare_array = r#"[{"id":5,"title":"Bare","permalink_url":"https://soundcloud.com/a/bare","duration":60000,"user":{"id":9,"username":"A","permalink_url":"https://soundcloud.com/a"}}]"#;
        let (user_tracks, user_next) =
            parse_soundcloud_tracks_json(bare_array.as_bytes(), MAX_ARTIST_TRACKS);
        assert!(user_next.is_none());
        assert_eq!(user_tracks.len(), 1);
        assert_eq!(user_tracks[0].channel_id.as_deref(), Some("9"));
    }

    #[test]
    fn page_cache_keys_distinguish_source_query_and_page_range() {
        let mut cache = PageLruCache::new(4);
        let k_yt_p1 = (
            SourceMode::YouTube,
            normalize_cache_query("  Lofi  Beats "),
            1,
            20,
        );
        let k_yt_p2 = (
            SourceMode::YouTube,
            normalize_cache_query("lofi beats"),
            21,
            40,
        );
        let k_sc_p1 = (
            SourceMode::SoundCloud,
            normalize_cache_query("lofi beats"),
            1,
            20,
        );

        cache.insert(
            k_yt_p1.clone(),
            CachedPage {
                tracks: Vec::new(),
                has_more: true,
                next_token: Some("TOK_YT_2".into()),
            },
        );
        cache.insert(
            k_sc_p1.clone(),
            CachedPage {
                tracks: Vec::new(),
                has_more: true,
                next_token: Some("https://api-v2.soundcloud.com/search/tracks?offset=20".into()),
            },
        );

        assert!(cache.get(&k_yt_p2).is_none());
        assert_eq!(
            cache.get(&k_yt_p1).and_then(|p| p.next_token),
            Some("TOK_YT_2".into())
        );
        assert_eq!(
            cache.get(&k_sc_p1).and_then(|p| p.next_token),
            Some("https://api-v2.soundcloud.com/search/tracks?offset=20".into())
        );
    }

    #[test]
    fn continuation_store_isolates_sources_and_offsets() {
        let store: ContinuationStore = Arc::new(Mutex::new(Vec::new()));
        store_continuation(&store, SourceMode::YouTube, "lofi", 21, "YT21".into());
        store_continuation(
            &store,
            SourceMode::SoundCloud,
            "lofi",
            21,
            "https://api-v2.soundcloud.com/search/tracks?offset=20".into(),
        );
        assert_eq!(
            lookup_continuation(&store, SourceMode::YouTube, "lofi", 21).as_deref(),
            Some("YT21")
        );
        assert_eq!(
            lookup_continuation(&store, SourceMode::SoundCloud, "lofi", 21).as_deref(),
            Some("https://api-v2.soundcloud.com/search/tracks?offset=20")
        );
        assert!(lookup_continuation(&store, SourceMode::YouTube, "lofi", 41).is_none());
    }

    #[test]
    fn parses_search_suggestions_deduped_and_capped() {
        let json = r#"["lofi",["Lofi Girl","lofi girl","  ","Lofi Beats","Lofi Hip Hop","Lofi Jazz","Lofi Chill","Lofi Study","Lofi Sleep"]]"#;
        let out = parse_search_suggestions_json(json, MAX_SUGGESTIONS);
        assert_eq!(
            out,
            vec![
                "Lofi Girl",
                "Lofi Beats",
                "Lofi Hip Hop",
                "Lofi Jazz",
                "Lofi Chill",
                "Lofi Study"
            ]
        );
        assert!(parse_search_suggestions_json("not json", 6).is_empty());
        assert!(parse_search_suggestions_json("{}", 6).is_empty());
        assert!(parse_search_suggestions_json(r#"["q"]"#, 6).is_empty());
        assert!(parse_search_suggestions_json(json, 0).is_empty());
    }

    #[test]
    fn artist_browser_url_handles_sources_and_fallbacks() {
        assert_eq!(
            artist_browser_url(
                "Artist",
                Some("UC123"),
                Some("https://www.youtube.com/@artist"),
                SourceMode::YouTube
            )
            .as_deref(),
            Some("https://www.youtube.com/@artist")
        );
        assert_eq!(
            artist_browser_url("Artist", Some("UC123"), None, SourceMode::YouTube).as_deref(),
            Some("https://www.youtube.com/channel/UC123")
        );
        assert_eq!(
            artist_browser_url("My Artist", None, None, SourceMode::YouTube).as_deref(),
            Some("https://www.youtube.com/results?search_query=My%20Artist")
        );
        assert_eq!(
            artist_browser_url("My Artist", None, None, SourceMode::SoundCloud).as_deref(),
            Some("https://soundcloud.com/search/sounds?q=My%20Artist")
        );
        assert_eq!(
            artist_browser_url(
                "Local Art",
                Some("x"),
                Some("https://example.com"),
                SourceMode::Local
            ),
            None
        );
    }

    #[test]
    fn parses_innertube_browse_lockup_view_models() {
        let json = r#"{
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "richGridRenderer": {
                                    "contents": [
                                        {
                                            "richItemRenderer": {
                                                "content": {
                                                    "lockupViewModel": {
                                                        "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                                                        "contentId": "lkVid111111",
                                                        "metadata": {
                                                            "lockupMetadataViewModel": {
                                                                "title": {"content": "Lockup Rich"}
                                                            }
                                                        },
                                                        "contentImage": {
                                                            "thumbnailViewModel": {
                                                                "image": {
                                                                    "sources": [
                                                                        {"url": "https://i.ytimg.com/vi/lkVid111111/mq.jpg", "width": 320, "height": 180},
                                                                        {"url": "https://i.ytimg.com/vi/lkVid111111/hq.jpg", "width": 480, "height": 360}
                                                                    ]
                                                                },
                                                                "overlays": [{
                                                                    "thumbnailBottomOverlayViewModel": {
                                                                        "badges": [{
                                                                            "thumbnailBadgeViewModel": {"text": "3:42"}
                                                                        }]
                                                                    }
                                                                }]
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        },
                                        {
                                            "richItemRenderer": {
                                                "content": {
                                                    "lockupViewModel": {
                                                        "contentType": "LOCKUP_CONTENT_TYPE_PLAYLIST",
                                                        "contentId": "PLskipThis1",
                                                        "metadata": {
                                                            "lockupMetadataViewModel": {
                                                                "title": {"content": "Skip Playlist"}
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        },
                                        {
                                            "horizontalListRenderer": {
                                                "items": [{
                                                    "lockupViewModel": {
                                                        "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                                                        "metadata": {
                                                            "lockupMetadataViewModel": {
                                                                "title": {"content": "Lockup Watch Fallback"}
                                                            }
                                                        },
                                                        "rendererContext": {
                                                            "commandContext": {
                                                                "onTap": {
                                                                    "innertubeCommand": {
                                                                        "watchEndpoint": {"videoId": "lkVid222222"}
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }]
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        }"#;
        let tracks = parse_innertube_browse_json(
            json.as_bytes(),
            MAX_ARTIST_TRACKS,
            "otuka",
            Some("UCOsWiNp00nogLqQ0x0mwdhg"),
            None,
        );
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, "lkVid111111");
        assert_eq!(tracks[0].title, "Lockup Rich");
        assert_eq!(tracks[0].artist, "otuka");
        assert_eq!(tracks[0].duration, 222);
        assert_eq!(
            tracks[0].art_url,
            "https://i.ytimg.com/vi/lkVid111111/hq.jpg"
        );
        assert_eq!(
            tracks[0].channel_id.as_deref(),
            Some("UCOsWiNp00nogLqQ0x0mwdhg")
        );
        assert_eq!(
            tracks[0].channel_url.as_deref(),
            Some("https://www.youtube.com/channel/UCOsWiNp00nogLqQ0x0mwdhg")
        );
        assert_eq!(tracks[1].id, "lkVid222222");
        assert_eq!(tracks[1].title, "Lockup Watch Fallback");
        assert_eq!(
            tracks[1].art_url,
            "https://i.ytimg.com/vi/lkVid222222/hqdefault.jpg"
        );
    }

    #[test]
    fn soundcloud_js_prefix_reader_handles_bundles_larger_than_cap() {
        let mut js = "a".repeat(975);
        js.push_str(r#"client_id:"AbCdEfGhIjKlMnOpQrStUvWxYz012345""#);
        js.push_str(&"z".repeat(MAX_SOUNDCLOUD_BYTES as usize + 1024));
        assert!(js.len() > MAX_SOUNDCLOUD_BYTES as usize);

        let prefix = read_prefix_from_reader(js.as_bytes(), MAX_SOUNDCLOUD_BYTES)
            .expect("prefix reader must not reject oversized JS bundles");
        assert_eq!(prefix.len(), MAX_SOUNDCLOUD_BYTES as usize);
        let text = String::from_utf8_lossy(&prefix);
        assert_eq!(
            extract_soundcloud_client_id(&text).as_deref(),
            Some("AbCdEfGhIjKlMnOpQrStUvWxYz012345")
        );
    }

    #[test]
    fn live_vision_player_metadata() {
        if std::env::var("FLYPLAYER_LIVE_TEST").ok().as_deref() != Some("1") {
            return;
        }
        for id in ["nOpZj9AdAoQ", "frHairMT7JE"] {
            let stream = try_resolve_youtube_innertube(0b1011, id, None)
                .unwrap_or_else(|| panic!("VISIONOS returned no direct audio for {id}"));
            assert_eq!(stream.client_idx, Some(2));
            assert!(stream.url.starts_with("https://"));
            eprintln!(
                "{id} VISIONOS {:?} {:?}s",
                stream.container_fmt, stream.duration_secs
            );
        }
    }

    #[test]
    fn live_v161_pagination_spotify_and_url_list() {
        if std::env::var("FLYPLAYER_LIVE_TEST").ok().as_deref() != Some("1") {
            return;
        }
        let run_pages = |source: SourceMode, query: &str| {
            let mut mgr = SearchManager::new();
            let (tx, rx) = std::sync::mpsc::channel();
            let cb: Arc<dyn Fn(SearchEvent) + Send + Sync> = Arc::new(move |ev: SearchEvent| {
                let _ = tx.send(ev);
            });
            mgr.search(query, source, cb.clone());
            let mut p1 = Vec::new();
            let p1_has_more = loop {
                match rx
                    .recv_timeout(std::time::Duration::from_secs(20))
                    .expect("p1 timeout")
                {
                    SearchEvent::Tracks { tracks, .. } => p1.extend(tracks),
                    SearchEvent::Finished { has_more, .. } => break has_more,
                    SearchEvent::Failed { error, .. } => panic!("{source:?} p1 failed: {error}"),
                }
            };
            assert!(!p1.is_empty(), "{source:?} p1 empty");
            assert!(p1_has_more, "{source:?} p1 has_more false");

            mgr.load_more(cb);
            let mut p2 = Vec::new();
            loop {
                match rx
                    .recv_timeout(std::time::Duration::from_secs(20))
                    .expect("p2 timeout")
                {
                    SearchEvent::Tracks { tracks, .. } => p2.extend(tracks),
                    SearchEvent::Finished { .. } => break,
                    SearchEvent::Failed { error, .. } => panic!("{source:?} p2 failed: {error}"),
                }
            }
            let p1_ids: HashSet<String> = p1.iter().map(|t| t.id.clone()).collect();
            let unique_p2: Vec<&Track> = p2.iter().filter(|t| !p1_ids.contains(&t.id)).collect();
            println!(
                "Desktop {source:?} Load More: p1={}, p2={}, unique_added={}",
                p1.len(),
                p2.len(),
                unique_p2.len()
            );
            assert!(
                !unique_p2.is_empty(),
                "{source:?} p2 returned 0 distinct tracks"
            );
        };

        run_pages(SourceMode::YouTube, "lofi hip hop");
        run_pages(SourceMode::SoundCloud, "lofi hip hop");

        let sp = crate::spotify_port::fetch_spotify_playlist(
            "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M",
        )
        .expect("live spotify playlist");
        println!(
            "Desktop Spotify playlist: '{}' {} tracks",
            sp.name,
            sp.tracks.len()
        );
        assert!(!sp.tracks.is_empty());

        let alb = crate::spotify_port::fetch_spotify_playlist(
            "https://open.spotify.com/album/4LH4d3cOWNNsVw41Gqt2kv",
        )
        .expect("live spotify album");
        println!(
            "Desktop Spotify album: '{}' {} tracks",
            alb.name,
            alb.tracks.len()
        );
        assert!(!alb.tracks.is_empty());

        let raw_links = "# sample\nhttps://www.youtube.com/watch?v=dQw4w9WgXcQ\nhttps://soundcloud.com/daftpunkofficialmusic/around-the-world\n";
        let urls = match crate::playlist_share::extract_from_text(raw_links).unwrap() {
            crate::playlist_share::ExtractedPlaylist::UrlList(u) => u,
            other => panic!("expected UrlList, got {other:?}"),
        };
        let (resolved, notices) = resolve_track_urls(&urls);
        println!(
            "Desktop URL-per-line import: resolved={} notices={:?}",
            resolved.len(),
            notices
        );
        assert_eq!(resolved.len(), 2);
    }
}
