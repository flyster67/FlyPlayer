//! Streaming yt-dlp search engine and stream URL resolver.

use crate::types::{hide_window, SourceMode, Track};
use serde_json::Value;
use std::collections::HashSet;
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
const MAX_INNERTUBE_BYTES: u64 = 2 * 1024 * 1024;
const INNERTUBE_SEARCH_URL: &str = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false";
const YOUTUBE_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const INNERTUBE_CLIENT_VERSION: &str = "2.20250101.00.00";
const YOUTUBE_SEARCH_PARAMS: &str = "EgIQAQ==";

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
type ContinuationEntry = (String, usize, String);
type ContinuationStore = Arc<Mutex<Vec<ContinuationEntry>>>;

/// Canonical form used for in-memory search page cache keys.
pub fn normalize_cache_query(query: &str) -> String {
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
        let norm_query = normalize_cache_query(&query);
        let cache_key = (source, norm_query.clone(), start, end);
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
        let continuations_ref = Arc::clone(&self.continuations);
        let http_agent_ref = Arc::clone(&self.http_agent);
        let source_str = source.as_str().to_string();

        thread::spawn(move || {
            if source == SourceMode::YouTube && !is_http_url(&query) {
                let agent = http_agent_ref.get_or_init(|| {
                    ureq::AgentBuilder::new()
                        .timeout_connect(Duration::from_secs(4))
                        .timeout_read(Duration::from_secs(5))
                        .timeout(Duration::from_secs(5))
                        .build()
                });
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
                    DirectSearchOutcome::Success {
                        tracks,
                        next_token,
                    } => {
                        if gen_ref.load(Ordering::SeqCst) != gen {
                            crate::types::trim_allocator();
                            return;
                        }
                        let has_continuation = next_token.is_some();
                        if let Some(token) = next_token {
                            store_continuation(
                                &continuations_ref,
                                &norm_query,
                                end + 1,
                                token,
                            );
                        }
                        let has_more = has_continuation || tracks.len() >= PAGE_SIZE;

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
                                    tracks: tracks.clone(),
                                    has_more,
                                },
                            );
                        }

                        loading_ref.store(false, Ordering::SeqCst);
                        has_more_ref.store(has_more, Ordering::SeqCst);
                        on_event(SearchEvent::Finished {
                            gen,
                            total: tracks.len(),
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

fn read_bounded_response(response: ureq::Response) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    response
        .into_reader()
        .take(MAX_INNERTUBE_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_INNERTUBE_BYTES {
        return None;
    }
    Some(buf)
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
        Some((tracks, next_token)) if !tracks.is_empty() => HttpSearchOutcome::Success {
            tracks,
            next_token,
        },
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

    let parsed = {
        let html = String::from_utf8_lossy(&buf);
        extract_yt_initial_data_json(&html)
            .and_then(|json| parse_innertube_search_json(json.as_bytes(), PAGE_SIZE))
    };
    drop(buf);
    crate::types::trim_allocator();

    match parsed {
        Some((tracks, next_token)) if !tracks.is_empty() => HttpSearchOutcome::Success {
            tracks,
            next_token,
        },
        _ => HttpSearchOutcome::Failed,
    }
}

fn lookup_continuation(
    continuations: &ContinuationStore,
    norm_query: &str,
    start: usize,
) -> Option<String> {
    let guard = continuations.lock().ok()?;
    guard
        .iter()
        .find(|(query, page_start, _)| query == norm_query && *page_start == start)
        .map(|(_, _, token)| token.clone())
}

fn store_continuation(
    continuations: &ContinuationStore,
    norm_query: &str,
    start: usize,
    token: String,
) {
    if token.is_empty() {
        return;
    }
    if let Ok(mut guard) = continuations.lock() {
        guard.retain(|(query, page_start, _)| !(query == norm_query && *page_start == start));
        while guard.len() >= MAX_CACHED_PAGES {
            guard.remove(0);
        }
        guard.push((norm_query.to_string(), start, token));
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
            HttpSearchOutcome::Success {
                tracks,
                next_token,
            } => {
                return DirectSearchOutcome::Success {
                    tracks,
                    next_token,
                };
            }
            HttpSearchOutcome::Stale => return DirectSearchOutcome::Stale,
            HttpSearchOutcome::Failed => {}
        }

        match fetch_html_search_page(agent, query, gen, gen_ref) {
            HttpSearchOutcome::Success {
                tracks,
                next_token,
            } => DirectSearchOutcome::Success {
                tracks,
                next_token,
            },
            HttpSearchOutcome::Stale => DirectSearchOutcome::Stale,
            HttpSearchOutcome::Failed => DirectSearchOutcome::Fallback,
        }
    } else {
        let Some(token) = lookup_continuation(continuations, norm_query, start) else {
            return DirectSearchOutcome::Fallback;
        };
        let body = innertube_continuation_body(&token);
        match fetch_innertube_page(agent, &body, gen, gen_ref) {
            HttpSearchOutcome::Success {
                tracks,
                next_token,
            } => DirectSearchOutcome::Success {
                tracks,
                next_token,
            },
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
    let continuations = section_list.get("continuations").and_then(Value::as_array)?;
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
        let duration = video
            .get("lengthText")
            .and_then(text_content)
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
        });
    }
}

fn parse_innertube_search_value(
    value: &Value,
    max_tracks: usize,
) -> Option<(Vec<Track>, Option<String>)> {
    let mut page = InnertubePage::new(max_tracks);

    if let Some(section_list) = value.pointer(
        "/contents/twoColumnSearchResultsRenderer/primaryContents/sectionListRenderer",
    ) {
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

fn extract_yt_initial_data_json(html: &str) -> Option<&str> {
    const MARKER: &str = "ytInitialData";
    let marker_idx = html.find(MARKER)?;
    let after_marker = &html[marker_idx + MARKER.len()..];
    let brace_offset = after_marker.find('{')?;
    let candidate = &html[marker_idx + MARKER.len() + brace_offset..];
    let bytes = candidate.as_bytes();

    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &byte) in bytes.iter().enumerate() {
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

pub fn resolve_stream_url_cancellable(
    url: &str,
    active_pid: &Arc<Mutex<Option<u32>>>,
) -> Result<String, String> {
    resolve_stream_url_with_generation(url, active_pid, None)
}

pub(crate) fn resolve_stream_url_with_generation(
    url: &str,
    active_pid: &Arc<Mutex<Option<u32>>>,
    generation: Option<(&AtomicU64, u64)>,
) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("Empty track URL".to_string());
    }

    let mut cmd = Command::new("yt-dlp");
    hide_window(&mut cmd);
    cmd.args([
        "-g",
        "-f",
        "bestaudio/best",
        "--no-playlist",
        "--no-warnings",
        "--socket-timeout",
        "8",
        trimmed,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let output = crate::audio_ffmpeg::output_cancellable(&mut cmd, active_pid, generation)
        .map_err(|e| format!("Failed to run yt-dlp: {e}"))?;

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
            "-f",
            "bestaudio/best",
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

    #[test]
    fn normalizes_cache_queries_ascii_only() {
        assert_eq!(
            normalize_cache_query("  Lo-Fi   BEATS\t\n עברית  "),
            "lo-fi beats עברית"
        );
        assert_eq!(normalize_cache_query("ÄÖÜ ABC"), "ÄÖÜ abc");
        assert_eq!(normalize_cache_query("   "), "");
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
}
