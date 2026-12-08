//! Streaming yt-dlp search engine and stream URL resolver.

use crate::types::{hide_window, SourceMode, Track};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const PAGE_SIZE: usize = 20;
const MAX_CACHED_PAGES: usize = 25;
const STREAM_FIRST_INDIVIDUAL: usize = 3;
const BATCH_MAX_TRACKS: usize = 5;
const BATCH_FLUSH_MS: u64 = 50;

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

#[derive(Debug, Clone)]
struct CachedPage {
    tracks: Vec<Track>,
    has_more: bool,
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
            last_query: String::new(),
            last_source: SourceMode::YouTube,
            last_end: 0,
        }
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

    pub fn load_more(
        &mut self,
        on_event: Arc<dyn Fn(SearchEvent) + Send + Sync>,
    ) -> Option<u64> {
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
        let cache_key = (source, query.clone(), start, end);
        if let Some(cached) = self.cache.lock().ok().and_then(|mut c| c.get(&cache_key)) {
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
        let source_str = source.as_str().to_string();

        thread::spawn(move || {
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
            let has_more = tracks.len() >= PAGE_SIZE;
            has_more_ref.store(has_more, Ordering::SeqCst);

            if let Ok(mut cache) = cache_ref.lock() {
                cache.insert(
                    cache_key,
                    CachedPage {
                        tracks: tracks.clone(),
                        has_more,
                    },
                );
            }

            on_event(SearchEvent::Finished {
                gen,
                total: tracks.len(),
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
    source_str: &str,
    start: usize,
    end: usize,
    replace_first: bool,
    gen_ref: &Arc<AtomicU64>,
    child_ref: &Arc<Mutex<Option<Child>>>,
    on_event: &Arc<dyn Fn(SearchEvent) + Send + Sync>,
) -> Result<Vec<Track>, Option<String>> {
    let start_s = start.to_string();
    let end_s = end.to_string();

    let mut cmd = Command::new("yt-dlp");
    hide_window(&mut cmd);
    cmd.env("PYTHONUNBUFFERED", "1")
        .args([
            "--lazy-playlist",
            "--flat-playlist",
            "-j",
            "--no-warnings",
            "--socket-timeout",
            "10",
            "--playlist-start",
            &start_s,
            "--playlist-end",
            &end_s,
            &target,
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
        if let Some(mut old) = guard.take() {
            let _ = old.kill();
            let _ = old.wait();
        }
        *guard = Some(child);
    }

    let (tx, rx) = mpsc::channel::<Track>();
    let gen_reader = Arc::clone(gen_ref);
    let src_owned = source_str.to_string();
    let reader_handle = thread::spawn(move || {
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
    });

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

    let mut stderr_text = String::new();
    if let Some(mut err_pipe) = stderr {
        let _ = err_pipe.read_to_string(&mut stderr_text);
    }

    let exit_status = child_ref
        .lock()
        .ok()
        .and_then(|mut g| g.take())
        .and_then(|mut c| c.wait().ok());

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
    trimmed.starts_with("http://") || trimmed.starts_with("https://")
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
            '/' | '\\' | '(' | ')' | '[' | ']' | '{' | '}' | '#' | '"' | ',' | ';' | ':'
            | '|' => cleaned.push(' '),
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

pub fn parse_track_json(line: &str, source_str: &str) -> Option<Track> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    if !val.is_object() {
        return None;
    }
    if is_non_playable_entry(&val, source_str) {
        return None;
    }

    let id = json_id(&val);
    let title = first_non_empty_str(&val, &["title", "track"])?;
    let artist = extract_artist(&val);
    let url = extract_url(&val, &id, source_str)?;
    if is_youtube_entry(&val, source_str) && is_non_watch_youtube_url(&url) {
        return None;
    }

    let mut art_url = extract_thumbnail(&val);
    if art_url.is_empty() && is_youtube_entry(&val, source_str) && is_youtube_video_id(&id) {
        art_url = format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg");
    }

    let duration = val
        .get("duration")
        .and_then(|d| d.as_f64().or_else(|| d.as_i64().map(|n| n as f64)))
        .map(|d| d.round().max(0.0) as i32)
        .unwrap_or(0);

    Some(Track {
        id,
        title,
        artist,
        url,
        art_url,
        duration,
        source: source_str.to_string(),
    })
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
                first_non_empty_str(val, &["webpage_url", "url", "original_url"]).is_some_and(
                    |u| {
                        is_http_url(&u)
                            && (!is_yt || !is_non_watch_youtube_url(&u))
                    },
                );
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

fn json_id(val: &Value) -> String {
    match val.get("id") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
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

pub fn resolve_stream_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("Empty track URL".to_string());
    }

    let mut cmd = Command::new("yt-dlp");
    hide_window(&mut cmd);
    let output = cmd
        .args([
            "-g",
            "--no-playlist",
            "--no-warnings",
            "--socket-timeout",
            "8",
            trimmed,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to start yt-dlp: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format_yt_dlp_error(output.status.code(), &stderr));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "yt-dlp returned no stream URL".to_string())
}

#[allow(dead_code)]
pub fn resolve_playlist_url(url: &str) -> Result<(String, Vec<Track>), String> {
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
    let output = cmd
        .args([
            "--lazy-playlist",
            "--flat-playlist",
            "-j",
            "--no-warnings",
            "--socket-timeout",
            "15",
            trimmed,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to start yt-dlp: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format_yt_dlp_error(output.status.code(), &stderr));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut title = None;
    let mut tracks = Vec::new();
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if title.is_none() {
            if let Ok(val) = serde_json::from_str::<Value>(line) {
                title = first_non_empty_str(&val, &["playlist_title", "playlist"]);
            }
        }
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            if val.get("_type").and_then(Value::as_str) == Some("playlist") {
                continue;
            }
        }
        if let Some(track) = parse_track_json(line, source_str) {
            tracks.push(track);
        }
    }

    if tracks.is_empty() {
        return Err("No tracks found in playlist".to_string());
    }

    Ok((
        title.unwrap_or_else(|| "Imported Playlist".to_string()),
        tracks,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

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
            build_search_target("https://www.youtube.com/watch?v=FvTaY10w2dQ", SourceMode::YouTube, 20),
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
}
