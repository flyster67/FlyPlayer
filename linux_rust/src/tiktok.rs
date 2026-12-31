//! TikTok audio extraction: yt-dlp primary with a JSON API fallback.
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::child_guard::{ChildGuard, StderrMode, DEFAULT_STDERR_CAP};
use crate::local::{track_from_local_path, StagingDir};
use crate::types::{trim_allocator, Track};

const TIKTOK_HOSTS: &[&str] = &[
    "tiktok.com",
    "www.tiktok.com",
    "m.tiktok.com",
    "vm.tiktok.com",
    "vt.tiktok.com",
];
const MAX_RESPONSE_BYTES: u64 = 15 * 1024 * 1024;
const MAX_JSON_LINE_BYTES: usize = 512 * 1024;

fn is_canceled(canceled: &AtomicBool, generation: (&AtomicU64, u64)) -> bool {
    canceled.load(Ordering::SeqCst) || generation.0.load(Ordering::Acquire) != generation.1
}
const HTTP_TIMEOUT_SECS: u64 = 5;
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36";
const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Matches only http(s) URLs whose authority is a known TikTok host.
pub fn is_tiktok_url(input: &str) -> bool {
    parse_tiktok_url(input.trim()).is_some()
}

/// Extracts the first TikTok URL from a pasted string.
pub fn extract_tiktok_url(input: &str) -> Option<String> {
    for token in input.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        let start = lower
            .find("https://")
            .or_else(|| lower.find("http://"))
            .unwrap_or(0);
        let candidate = trim_url_punctuation(&token[start..]);
        if parse_tiktok_url(candidate).is_some() {
            return Some(candidate.to_string());
        }
    }
    None
}

fn trim_url_punctuation(value: &str) -> &str {
    let value = value.trim_matches(|ch: char| {
        matches!(
            ch,
            '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '!'
        )
    });
    value.trim_end_matches('.')
}

fn parse_tiktok_url(input: &str) -> Option<()> {
    let (scheme, rest) = input.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    if rest.is_empty() {
        return None;
    }

    let authority_end = rest
        .find(|ch| ch == '/' || ch == '?' || ch == '#')
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return None;
    }

    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port.split(':').next().unwrap_or(host_port);
    let host = host.trim_end_matches('.');
    TIKTOK_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
        .then_some(())
}

fn video_id_from_url(url: &str) -> Option<String> {
    let path = url
        .split(|ch: char| ch == '?' || ch == '#')
        .next()
        .unwrap_or(url);
    let after_scheme = path.split_once("://").map(|(_, rest)| rest).unwrap_or(path);
    let path = after_scheme
        .split_once('/')
        .map(|(_, rest)| rest)
        .unwrap_or("");

    path.split('/')
        .rev()
        .find(|segment| segment.len() >= 6 && segment.chars().all(|ch| ch.is_ascii_digit()))
        .map(str::to_string)
}

/// One index record: legacy `video_id -> filename` strings still load.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum IndexEntry {
    Legacy(String),
    Detailed {
        filename: String,
        #[serde(default)]
        title: String,
    },
}

impl IndexEntry {
    fn filename(&self) -> &str {
        match self {
            IndexEntry::Legacy(filename) => filename,
            IndexEntry::Detailed { filename, .. } => filename,
        }
    }

    fn title(&self) -> &str {
        match self {
            IndexEntry::Legacy(_) => "",
            IndexEntry::Detailed { title, .. } => title,
        }
    }
}

/// Map of TikTok video id to downloaded filename and title.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TiktokIndex {
    entries: HashMap<String, IndexEntry>,
}

impl TiktokIndex {
    pub fn load(dir: &Path) -> Self {
        match crate::fs_safe::load_json_strict(&dir.join("tiktok_index.json")) {
            crate::fs_safe::LoadOutcome::Loaded(index) => index,
            crate::fs_safe::LoadOutcome::Missing | crate::fs_safe::LoadOutcome::Corrupt(_) => {
                Self::default()
            }
        }
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        crate::fs_safe::atomic_write_json(&dir.join("tiktok_index.json"), &self.entries, true, false)
    }

    pub fn lookup_existing(&mut self, dir: &Path, video_id: &str) -> Option<PathBuf> {
        let filename = self.entries.get(video_id)?.filename().to_string();
        let path = dir.join(&filename);
        if path
            .file_name()
            .is_some_and(|name| name == filename.as_str())
            && path.is_file()
        {
            Some(path)
        } else {
            self.entries.remove(video_id);
            let _ = self.save(dir);
            None
        }
    }

    pub fn insert(&mut self, dir: &Path, video_id: &str, filename: &str) -> io::Result<()> {
        let title = self
            .entries
            .get(video_id)
            .map(|entry| entry.title().to_string())
            .unwrap_or_default();
        let entry = if title.is_empty() {
            IndexEntry::Legacy(filename.to_string())
        } else {
            IndexEntry::Detailed {
                filename: filename.to_string(),
                title,
            }
        };
        self.entries.insert(video_id.to_string(), entry);
        self.save(dir)
    }

    pub fn update_filename(
        &mut self,
        dir: &Path,
        old_filename: &str,
        new_filename: &str,
    ) -> io::Result<()> {
        self.update_track(dir, old_filename, new_filename, "")
    }

    pub fn update_track(
        &mut self,
        dir: &Path,
        old_filename: &str,
        new_filename: &str,
        new_title: &str,
    ) -> io::Result<()> {
        let mut changed = false;
        for entry in self.entries.values_mut() {
            if entry.filename() == old_filename {
                *entry = IndexEntry::Detailed {
                    filename: new_filename.to_string(),
                    title: new_title.to_string(),
                };
                changed = true;
            }
        }
        if changed {
            self.save(dir)
        } else {
            Ok(())
        }
    }

    pub fn remove_by_filename(&mut self, dir: &Path, filename: &str) -> io::Result<bool> {
        let before = self.entries.len();
        self.entries.retain(|_, entry| entry.filename() != filename);
        if self.entries.len() == before {
            return Ok(false);
        }
        self.save(dir)?;
        Ok(true)
    }
}

#[derive(Debug)]
pub enum TiktokExtractOutcome {
    Ready {
        track: Track,
        video_id: String,
        already_in_library: bool,
    },
    Error(String),
    Canceled,
}

#[derive(Debug, Default)]
pub struct TiktokManager {
    in_flight: Arc<Mutex<HashMap<String, Arc<Mutex<Option<u32>>>>>>,
    canceled: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
}

impl TiktokManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::AcqRel);
        if let Ok(jobs) = self.in_flight.lock() {
            for pid in jobs.values() {
                crate::child_guard::cancel_async(pid);
            }
        }
        // Each worker owns its directory until its last child has been reaped.
    }

    pub fn start_extract(
        &self,
        url: String,
        tiktok_dir: PathBuf,
        fallback_api: String,
        on_status: impl Fn(String) + Send + Sync + 'static,
        on_done: impl FnOnce(TiktokExtractOutcome) + Send + 'static,
    ) -> Result<(), String> {
        let key = url.trim().to_string();
        if key.is_empty() {
            return Err("Empty TikTok URL".into());
        }

        let active_pid = Arc::new(Mutex::new(None));
        let expected_gen = self.generation.load(Ordering::Acquire);
        {
            let mut guard = self
                .in_flight
                .lock()
                .map_err(|_| "TikTok manager lock poisoned".to_string())?;
            if guard.contains_key(&key) {
                return Err("TikTok extraction already in progress".into());
            }
            guard.insert(key.clone(), Arc::clone(&active_pid));
        }

        self.canceled.store(false, Ordering::SeqCst);
        let in_flight = Arc::clone(&self.in_flight);
        let canceled = Arc::clone(&self.canceled);
        let generation = Arc::clone(&self.generation);
        let dir = tiktok_dir;
        let job_key = key;

        thread::spawn(move || {
            let outcome = run_extract(
                &url,
                &dir,
                &fallback_api,
                &on_status,
                &active_pid,
                &canceled,
                (&generation, expected_gen),
            );

            if let Ok(mut guard) = in_flight.lock() {
                guard.remove(&job_key);
            }
            on_done(outcome);
            trim_allocator();
        });

        Ok(())
    }
}

struct Extracted {
    track: Track,
    video_id: String,
    already_in_library: bool,
}

fn run_extract(
    url: &str,
    dir: &Path,
    fallback_api: &str,
    on_status: &(dyn Fn(String) + Send + Sync),
    active_pid: &Arc<Mutex<Option<u32>>>,
    canceled: &Arc<AtomicBool>,
    generation: (&AtomicU64, u64),
) -> TiktokExtractOutcome {
    if is_canceled(canceled, generation) {
        return TiktokExtractOutcome::Canceled;
    }
    on_status("Downloading TikTok...".into());
    let job = match StagingDir::reserve(dir, "tiktok") {
        Ok(job) => job,
        Err(e) => {
            return TiktokExtractOutcome::Error(format!(
                "Cannot create TikTok staging directory: {e}"
            ))
        }
    };
    let result =
        tier_one(url, dir, &job.0, active_pid, canceled, generation).or_else(|primary_error| {
            if is_canceled(canceled, generation) {
                return Err(primary_error);
            }
            tier_two(
                url,
                dir,
                &job.0,
                fallback_api,
                on_status,
                active_pid,
                canceled,
                generation,
            )
            .map_err(|fallback_error| {
                format!("yt-dlp: {primary_error}; fallback: {fallback_error}")
            })
        });
    match result {
        Ok(extracted) => TiktokExtractOutcome::Ready {
            track: extracted.track,
            video_id: extracted.video_id,
            already_in_library: extracted.already_in_library,
        },
        Err(_) if is_canceled(canceled, generation) => TiktokExtractOutcome::Canceled,
        Err(error) => TiktokExtractOutcome::Error(error),
    }
}

fn tier_one(
    url: &str,
    dir: &Path,
    staging: &Path,
    active_pid: &Arc<Mutex<Option<u32>>>,
    canceled: &Arc<AtomicBool>,
    generation: (&AtomicU64, u64),
) -> Result<Extracted, String> {
    if let Some(existing) = video_id_from_url(url).and_then(|id| existing_track(dir, &id)) {
        return Ok(existing);
    }
    if is_canceled(canceled, generation) {
        return Err("canceled".into());
    }

    let home_arg = format!("home:{}", staging.display());
    let temp_arg = format!("temp:{}", staging.display());
    let mut command = Command::new("yt-dlp");
    command.args([
        "--ignore-config",
        "--no-playlist",
        "--no-part",
        "--newline",
        "-x",
        "--audio-format",
        "mp3",
        "--audio-quality",
        "2",
        "--embed-metadata",
        "--print-json",
        "--no-simulate",
        "--paths",
        &home_arg,
        "--paths",
        &temp_arg,
        "-o",
        "download.%(ext)s",
        url,
    ]);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let (status, last_json, stderr_bytes) =
        run_ytdlp_last_json_cancellable(&mut command, active_pid, canceled, generation)?;

    if is_canceled(canceled, generation) {
        return Err("canceled".into());
    }
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let message = stderr.trim();
        return Err(if message.is_empty() {
            format!("yt-dlp exited with {status}")
        } else {
            message.to_string()
        });
    }

    let json = last_json.ok_or_else(|| "yt-dlp returned no JSON metadata".to_string())?;

    let video_id = resolved_id(&json, url)?;
    let title = json.get("title").and_then(Value::as_str).unwrap_or("");
    let artist = json.get("uploader").and_then(Value::as_str).unwrap_or("");
    let duration = json.get("duration").and_then(Value::as_i64).unwrap_or(0) as i32;
    publish_track(
        dir,
        &staging.join("download.mp3"),
        video_id,
        title,
        artist,
        duration,
    )
}

fn read_last_json_object(reader: impl Read) -> Option<Value> {
    let mut reader = BufReader::new(reader);
    let mut line_buf = Vec::new();
    let mut last_json = None;
    loop {
        line_buf.clear();
        match reader.read_until(b'\n', &mut line_buf) {
            Ok(0) => break,
            Ok(_) => {
                if line_buf.len() > MAX_JSON_LINE_BYTES {
                    continue;
                }
                let text = String::from_utf8_lossy(&line_buf);
                let trimmed = text.trim();
                if trimmed.starts_with('{') {
                    if let Ok(val @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
                        last_json = Some(val);
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    last_json
}

fn run_ytdlp_last_json_cancellable(
    command: &mut Command,
    active_pid: &Arc<Mutex<Option<u32>>>,
    canceled: &AtomicBool,
    generation: (&AtomicU64, u64),
) -> Result<(ExitStatus, Option<Value>, Vec<u8>), String> {
    let mut child = ChildGuard::spawn(
        command,
        Some(Arc::clone(active_pid)),
        Some(&|| is_canceled(canceled, generation)),
        StderrMode::Head(DEFAULT_STDERR_CAP),
    )
    .map_err(|error| {
        if is_canceled(canceled, generation) {
            "canceled".to_string()
        } else {
            format!("yt-dlp unavailable: {error}")
        }
    })?;
    let last_json = child.take_stdout().and_then(read_last_json_object);
    let status = child
        .wait()
        .map_err(|error| format!("yt-dlp wait failed: {error}"))?;
    let stderr_bytes = child.finish_stderr().unwrap_or_default();
    drop(child);
    Ok((status, last_json, stderr_bytes))
}

fn resolved_id(data: &Value, url: &str) -> Result<String, String> {
    data.get("id")
        .and_then(|id| match id {
            Value::String(s) if !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()) => {
                Some(s.clone())
            }
            _ => id.as_u64().map(|n| n.to_string()),
        })
        .or_else(|| video_id_from_url(url))
        .ok_or_else(|| "Missing numeric TikTok video ID".into())
}

fn existing_track(dir: &Path, video_id: &str) -> Option<Extracted> {
    let mut index = TiktokIndex::load(dir);
    let path = index.lookup_existing(dir, video_id)?;
    let mut track = track_from_local_path(&path);
    if let Some(title) = index
        .entries
        .get(video_id)
        .map(IndexEntry::title)
        .filter(|s| !s.is_empty())
    {
        track.title = title.to_owned();
    }
    Some(Extracted {
        track,
        video_id: video_id.to_owned(),
        already_in_library: true,
    })
}

fn publish_track(
    dir: &Path,
    part: &Path,
    video_id: String,
    title: &str,
    artist: &str,
    duration: i32,
) -> Result<Extracted, String> {
    // Another job may have completed while the media was in flight.
    static PUBLISH: Mutex<()> = Mutex::new(());
    let _guard = PUBLISH.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(existing) = existing_track(dir, &video_id) {
        return Ok(existing);
    }
    if !part
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() != 0)
    {
        return Err("Missing TikTok audio output".into());
    }
    let path = crate::fs_safe::publish_no_clobber(part, &dir.join(format!("{video_id}.mp3")))
        .map_err(|e| format!("finalize audio: {e}"))?;
    if let Some(filename) = path.file_name().and_then(|name| name.to_str()) {
        TiktokIndex::load(dir)
            .insert(dir, &video_id, filename)
            .map_err(|e| format!("Audio saved but TikTok index update failed: {e}"))?;
    }
    let track = build_track(&path, title, artist, duration);
    Ok(Extracted {
        track,
        video_id,
        already_in_library: false,
    })
}

fn tier_two(
    url: &str,
    dir: &Path,
    staging: &Path,
    fallback_api: &str,
    on_status: &(dyn Fn(String) + Send + Sync),
    active_pid: &Arc<Mutex<Option<u32>>>,
    canceled: &Arc<AtomicBool>,
    generation: (&AtomicU64, u64),
) -> Result<Extracted, String> {
    if fallback_api.trim().is_empty() {
        return Err("no fallback API configured".into());
    }

    on_status("Fallback resolver...".into());
    if is_canceled(canceled, generation) {
        return Err("canceled".into());
    }

    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
        .build();

    let api_url = format!(
        "{}{}url={}",
        fallback_api,
        if fallback_api.contains('?') { '&' } else { '?' },
        urlencode(url)
    );
    let response = agent
        .get(&api_url)
        .set("User-Agent", USER_AGENT)
        .set("Accept", "application/json")
        .call()
        .map_err(|error| format!("fallback request failed: {error}"))?;

    let content_type = response
        .header("Content-Type")
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("text/html") {
        return Err("fallback resolver returned HTML".into());
    }

    let body = read_capped(response, MAX_RESPONSE_BYTES)?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|error| format!("fallback JSON parse failed: {error}"))?;

    if let Some(code) = value.get("code").and_then(Value::as_i64) {
        if code != 0 {
            let message = value
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(format!("fallback resolver error: {message}"));
        }
    }

    let data = value
        .get("data")
        .filter(|data| data.is_object())
        .ok_or_else(|| "fallback resolver returned no data".to_string())?;

    let video_id = resolved_id(data, url)?;
    if let Some(existing) = existing_track(dir, &video_id) {
        return Ok(existing);
    }
    if is_canceled(canceled, generation) {
        return Err("canceled".into());
    }
    let media_url = data
        .get("music")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            data.get("play")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        })
        .ok_or_else(|| "fallback resolver returned no audio URL".to_string())?;

    let title = data.get("title").and_then(Value::as_str).unwrap_or("");
    let artist = data
        .get("author")
        .and_then(|author| author.get("nickname").or_else(|| author.get("unique_id")))
        .and_then(Value::as_str)
        .unwrap_or("");
    let duration = data.get("duration").and_then(Value::as_i64).unwrap_or(0) as i32;

    let part = staging.join("fallback.mp3.part");
    let source = staging.join("fallback.source");

    let media = agent
        .get(media_url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|error| format!("fallback media download failed: {error}"))?;
    let media_type = media
        .header("Content-Type")
        .unwrap_or("")
        .to_ascii_lowercase();
    if !is_media_type(&media_type) {
        return Err(format!(
            "fallback media rejected content type: {media_type}"
        ));
    }

    let is_mp3 = media_type.contains("audio/mpeg")
        || media_type.contains("audio/mp3")
        || media_url
            .split(|ch: char| ch == '?' || ch == '#')
            .next()
            .unwrap_or(media_url)
            .to_ascii_lowercase()
            .ends_with(".mp3");

    let dest = if is_mp3 { &part } else { &source };
    stream_to_file_capped(media, dest, MAX_RESPONSE_BYTES, canceled, generation)?;
    if !is_mp3 {
        let result = transcode(&source, &part, active_pid, canceled, generation);
        let _ = fs::remove_file(&source);
        result?;
    }

    if is_canceled(canceled, generation) {
        return Err("canceled".into());
    }
    publish_track(dir, &part, video_id, title, artist, duration)
}

fn transcode_command(source: &Path, target: &Path) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(source)
        .args(["-vn", "-sn", "-dn", "-c:a", "libmp3lame", "-q:a", "2"])
        .args(["-f", "mp3"])
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

fn transcode(
    source: &Path,
    target: &Path,
    active_pid: &Arc<Mutex<Option<u32>>>,
    canceled: &Arc<AtomicBool>,
    generation: (&AtomicU64, u64),
) -> Result<(), String> {
    if is_canceled(canceled, generation) {
        return Err("canceled".into());
    }

    let mut command = transcode_command(source, target);
    let output = crate::child_guard::output_cancellable_capped(
        &mut command,
        active_pid,
        Some(generation),
        0,
        DEFAULT_STDERR_CAP,
    )
    .map_err(|error| {
        if error.kind() == io::ErrorKind::Interrupted {
            "canceled".to_string()
        } else {
            format!("ffmpeg unavailable: {error}")
        }
    })?;

    if is_canceled(canceled, generation) {
        let _ = fs::remove_file(target);
        return Err("canceled".into());
    }
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("ffmpeg failed: {}", stderr.trim()));
    }
    if !target.exists() {
        return Err("ffmpeg produced no output".into());
    }
    Ok(())
}

fn stream_reader_to_file_capped(
    reader: impl Read,
    dest: &Path,
    expected_len: Option<u64>,
    limit: u64,
    canceled: &AtomicBool,
    generation: (&AtomicU64, u64),
) -> Result<(), String> {
    struct ResponseReader<R> {
        inner: R,
        error: Option<String>,
    }
    impl<R: Read> Read for ResponseReader<R> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let result = self.inner.read(buffer);
            if let Err(error) = &result {
                if error.kind() != io::ErrorKind::Interrupted {
                    self.error = Some(format!("response read failed: {error}"));
                }
            }
            result
        }
    }
    let mut reader = ResponseReader {
        inner: reader,
        error: None,
    };
    crate::fs_safe::download_to_file_verified_until(
        &mut reader,
        dest,
        expected_len,
        Some(limit),
        &mut || is_canceled(canceled, generation),
    )
    .map(|_| ())
    .map_err(|error| {
        if let Some(message) = reader.error {
            return message;
        }
        match (error.kind(), error.to_string().as_str()) {
            (io::ErrorKind::Interrupted, "Download cancelled") => "canceled".into(),
            (io::ErrorKind::InvalidData, "Download exceeded size limit") => {
                "response exceeded size limit".into()
            }
            (io::ErrorKind::UnexpectedEof, "Incomplete download") => {
                format!("response read failed: {error}")
            }
            _ => format!("write audio: {error}"),
        }
    })
}

fn stream_to_file_capped(
    response: ureq::Response,
    dest: &Path,
    limit: u64,
    canceled: &AtomicBool,
    generation: (&AtomicU64, u64),
) -> Result<(), String> {
    let expected_len = response
        .header("Content-Length")
        .and_then(|value| value.parse::<u64>().ok());
    if let Some(length) = expected_len {
        if length > limit {
            return Err(format!("response too large ({length} bytes)"));
        }
    }
    stream_reader_to_file_capped(
        response.into_reader().take(limit.saturating_add(1)),
        dest,
        expected_len,
        limit,
        canceled,
        generation,
    )
}

fn read_capped(response: ureq::Response, limit: u64) -> Result<Vec<u8>, String> {
    if let Some(length) = response
        .header("Content-Length")
        .and_then(|value| value.parse::<u64>().ok())
    {
        if length > limit {
            return Err(format!("response too large ({length} bytes)"));
        }
    }

    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("response read failed: {error}"))?;
    if bytes.len() as u64 > limit {
        return Err("response exceeded size limit".into());
    }
    Ok(bytes)
}

fn is_media_type(content_type: &str) -> bool {
    if content_type.is_empty() {
        return true;
    }
    content_type.starts_with("audio/")
        || content_type.starts_with("video/")
        || content_type.contains("octet-stream")
        || content_type.contains("mpeg")
        || content_type.contains("mp3")
        || content_type.contains("ogg")
}

fn urlencode(input: &str) -> String {
    let mut encoded = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                encoded.push('%');
                encoded.push(char::from(HEX[(byte >> 4) as usize]));
                encoded.push(char::from(HEX[(byte & 0x0F) as usize]));
            }
        }
    }
    encoded
}

fn build_track(path: &Path, title: &str, artist: &str, duration: i32) -> Track {
    let url = path.to_string_lossy().into_owned();
    Track {
        id: url.clone(),
        title: non_empty(title, "TikTok video"),
        artist: non_empty(artist, "TikTok"),
        url,
        art_url: String::new(),
        duration,
        source: "Local".into(),
        ..Track::default()
    }
}

fn non_empty(value: &str, fallback: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        fallback.into()
    } else {
        value.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "flyplayer-tiktok-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cancellation_leaves_cleanup_to_each_worker() {
        let dir = temp_dir("ownership");
        let shared = dir.join(".staging");
        fs::create_dir(&shared).unwrap();
        fs::write(shared.join("mine.txt"), b"keep").unwrap();
        let first = StagingDir::reserve(&dir, "tiktok").unwrap();
        let second = StagingDir::reserve(&dir, "tiktok").unwrap();
        let path = first.0.clone();
        fs::write(path.join("download.mp3"), b"half").unwrap();
        assert!(crate::local::scan_folder(&dir).is_empty());
        TiktokManager::new().cancel();
        assert!(path.exists());
        drop(first);
        assert!(!path.exists());
        assert!(second.0.exists());
        drop(second);
        assert_eq!(fs::read(shared.join("mine.txt")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fallback_resolves_renamed_track_before_requiring_media_url() {
        let dir = temp_dir("fallback-index");
        let original = dir.join("My track.mp3");
        fs::write(&original, b"keep").unwrap();
        TiktokIndex::default()
            .insert(&dir, "123456", "My track.mp3")
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}/", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let _ = BufReader::new(&socket)
                .lines()
                .map_while(Result::ok)
                .take_while(|line| !line.is_empty())
                .count();
            let body = br#"{"data":{"id":123456}}"#;
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .unwrap();
            socket.write_all(body).unwrap();
        });
        let job = StagingDir::reserve(&dir, "tiktok").unwrap();
        let existing = tier_two(
            "https://vm.tiktok.com/abc/",
            &dir,
            &job.0,
            &api,
            &|_| {},
            &Arc::default(),
            &Arc::default(),
            (&AtomicU64::new(0), 0),
        )
        .unwrap();
        server.join().unwrap();
        assert!(existing.already_in_library);
        assert_eq!(existing.track.url, original.to_string_lossy());
        assert_eq!(fs::read(original).unwrap(), b"keep");
        drop(job);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn publication_preserves_unindexed_names_and_rechecks_index() {
        let dir = temp_dir("publication");
        let original = dir.join("123456.mp3");
        fs::write(&original, b"mine").unwrap();
        let part = dir.join(".part");
        fs::write(&part, b"audio").unwrap();
        let saved = publish_track(&dir, &part, "123456".into(), "", "", 0).unwrap();
        assert_eq!(
            saved.track.url,
            dir.join("123456 (2).mp3").to_string_lossy()
        );
        fs::write(&part, b"other").unwrap();
        let existing = publish_track(&dir, &part, "123456".into(), "", "", 0).unwrap();
        assert!(existing.already_in_library);
        assert_eq!(fs::read(&existing.track.url).unwrap(), b"audio");
        assert_eq!(fs::read(original).unwrap(), b"mine");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn matches_all_supported_tiktok_hosts() {
        let urls = [
            "http://tiktok.com/@user/video/1234567890",
            "https://www.tiktok.com/@user/video/1234567890",
            "https://m.tiktok.com/@user/video/1234567890",
            "https://vm.tiktok.com/ZMabc123/",
            "https://vt.tiktok.com/ZSabc123/",
        ];

        for url in urls {
            assert!(is_tiktok_url(url), "{url}");
            assert_eq!(extract_tiktok_url(url).as_deref(), Some(url));
        }
    }

    #[test]
    fn rejects_non_tiktok_urls() {
        let urls = [
            "https://youtube.com/watch?v=123",
            "https://not-tiktok.com/@user/video/1234567890",
            "https://tiktok.com.evil.example/@user/video/1234567890",
            "https://www.tiktok.com.evil.example/x",
            "ftp://tiktok.com/@user/video/1234567890",
            "https://example.com/?next=https://tiktok.com/x",
        ];

        for url in urls {
            assert!(!is_tiktok_url(url), "{url}");
            assert_eq!(extract_tiktok_url(url), None, "{url}");
        }
    }

    #[test]
    fn extracts_url_from_surrounding_text() {
        assert_eq!(
            extract_tiktok_url("watch: https://vm.tiktok.com/ZMabc123/ now").as_deref(),
            Some("https://vm.tiktok.com/ZMabc123/")
        );
        assert_eq!(
            extract_tiktok_url("(https://www.tiktok.com/@user/video/1234567890)").as_deref(),
            Some("https://www.tiktok.com/@user/video/1234567890")
        );
    }

    #[test]
    fn index_dedups_and_self_heals_missing_files() {
        let dir = temp_dir("index");
        let file = dir.join("abc123.mp3");
        fs::write(&file, b"audio").unwrap();

        let mut index = TiktokIndex::load(&dir);
        index.insert(&dir, "abc123", "abc123.mp3").unwrap();
        index.insert(&dir, "abc123", "abc123.mp3").unwrap();
        assert_eq!(index.entries.len(), 1);
        assert_eq!(index.lookup_existing(&dir, "abc123"), Some(file.clone()));

        index
            .update_filename(&dir, "abc123.mp3", "renamed.mp3")
            .unwrap();
        assert_eq!(
            index.entries.get("abc123").map(IndexEntry::filename),
            Some("renamed.mp3")
        );
        index
            .update_filename(&dir, "renamed.mp3", "abc123.mp3")
            .unwrap();

        fs::remove_file(&file).unwrap();
        assert_eq!(index.lookup_existing(&dir, "abc123"), None);
        assert!(!index.entries.contains_key("abc123"));
        assert!(!TiktokIndex::load(&dir).entries.contains_key("abc123"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn update_track_persists_filename_and_title_and_keeps_local_fingerprint() {
        let dir = temp_dir("update-track");
        let original = dir.join("abc123.mp3");
        fs::write(&original, b"tiktok audio bytes").unwrap();
        let before = crate::local::compute_file_fingerprint(&original).unwrap();

        let mut index = TiktokIndex::load(&dir);
        index.insert(&dir, "abc123", "abc123.mp3").unwrap();
        index
            .update_track(&dir, "abc123.mp3", "New Title.mp3", "New Title")
            .unwrap();

        let renamed = dir.join("New Title.mp3");
        fs::rename(&original, &renamed).unwrap();

        let reloaded = TiktokIndex::load(&dir);
        match reloaded.entries.get("abc123") {
            Some(IndexEntry::Detailed { filename, title }) => {
                assert_eq!(filename, "New Title.mp3");
                assert_eq!(title, "New Title");
            }
            other => panic!("unexpected entry: {other:?}"),
        }

        let scanned = crate::local::scan_folder(&dir);
        let track = scanned
            .iter()
            .find(|track| track.url == renamed.to_string_lossy())
            .expect("renamed track is scanned");
        assert_eq!(track.title, "New Title");
        assert_eq!(track.source, "Local");
        assert_eq!(
            crate::local::compute_file_fingerprint(&renamed).unwrap(),
            before
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn remove_by_filename_prunes_entry_and_persists() {
        let dir = temp_dir("remove-by-filename");
        let mut index = TiktokIndex::load(&dir);
        index.insert(&dir, "abc123", "abc123.mp3").unwrap();
        index.insert(&dir, "def456", "def456.mp3").unwrap();

        assert!(index.remove_by_filename(&dir, "abc123.mp3").unwrap());
        assert!(!index.entries.contains_key("abc123"));
        assert!(!index.remove_by_filename(&dir, "missing.mp3").unwrap());

        let reloaded = TiktokIndex::load(&dir);
        assert!(!reloaded.entries.contains_key("abc123"));
        assert!(reloaded.entries.contains_key("def456"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fallback_download_rejects_truncated_content_length() {
        let job = crate::fs_safe::TempJobDir::new("tiktok-truncated").unwrap();
        let dest = job.path().join("audio.mp3");
        let canceled = AtomicBool::new(false);
        let generation = AtomicU64::new(0);
        let response = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort"
            .parse::<ureq::Response>()
            .unwrap();
        let error =
            stream_to_file_capped(response, &dest, 10, &canceled, (&generation, 0)).unwrap_err();
        assert!(error.starts_with("response read failed: "), "{error}");
        assert!(!dest.exists());

        let error = stream_reader_to_file_capped(
            io::Cursor::new(b"short"),
            &dest,
            Some(10),
            10,
            &canceled,
            (&generation, 0),
        )
        .unwrap_err();
        assert_eq!(error, "response read failed: Incomplete download");
        assert!(!dest.exists());
    }

    #[test]
    fn stream_reader_preserves_read_errors_and_cleans_up() {
        struct FailingReader;
        impl Read for FailingReader {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("broken response"))
            }
        }
        let job = crate::fs_safe::TempJobDir::new("tiktok-read-error").unwrap();
        let dest = job.path().join("audio.mp3");
        let error = stream_reader_to_file_capped(
            FailingReader,
            &dest,
            None,
            10,
            &AtomicBool::new(false),
            (&AtomicU64::new(0), 0),
        )
        .unwrap_err();
        assert_eq!(error, "response read failed: broken response");
        assert!(!dest.exists());
    }

    #[test]
    fn stream_reader_to_file_capped_enforces_limit_and_cleans_up() {
        let dir = temp_dir("stream-cap");
        let ok_path = dir.join("ok.mp3");
        let cancel = AtomicBool::new(false);
        let generation = AtomicU64::new(1);
        stream_reader_to_file_capped(
            io::Cursor::new(b"hello"),
            &ok_path,
            None,
            5,
            &cancel,
            (&generation, 1),
        )
        .unwrap();
        assert_eq!(fs::read(&ok_path).unwrap(), b"hello");

        let big_path = dir.join("big.mp3");
        let err = stream_reader_to_file_capped(
            io::Cursor::new(vec![1u8; 1025]),
            &big_path,
            None,
            1024,
            &cancel,
            (&generation, 1),
        )
        .unwrap_err();
        assert_eq!(err, "response exceeded size limit");
        assert!(!big_path.exists());

        // Stale generation cancels even when shared `canceled` has been reset to false.
        let stale_path = dir.join("stale.mp3");
        let err = stream_reader_to_file_capped(
            io::Cursor::new(b"data"),
            &stale_path,
            None,
            1024,
            &cancel,
            (&generation, 0),
        )
        .unwrap_err();
        assert_eq!(err, "canceled");
        assert!(!stale_path.exists());

        cancel.store(true, Ordering::SeqCst);
        let cancelled_path = dir.join("cancelled.mp3");
        let err = stream_reader_to_file_capped(
            io::Cursor::new(b"data"),
            &cancelled_path,
            None,
            1024,
            &cancel,
            (&generation, 1),
        )
        .unwrap_err();
        assert_eq!(err, "canceled");
        assert!(!cancelled_path.exists());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn read_last_json_object_survives_large_progress_prefix() {
        let mut data = Vec::new();
        for _ in 0..10_000 {
            data.extend_from_slice(b"[download]  12.3% of 10.00MiB at 1.00MiB/s ETA 00:08\n");
        }
        assert!(data.len() > 512 * 1024);
        data.extend_from_slice(br#"{"id":"999999","title":"Final"}"#);
        data.push(b'\n');
        let json = read_last_json_object(io::Cursor::new(data)).unwrap();
        assert_eq!(json.get("id").and_then(Value::as_str), Some("999999"));
        assert_eq!(json.get("title").and_then(Value::as_str), Some("Final"));
    }

    #[test]
    fn transcode_selects_mp3_muxer_before_partial_path() {
        let command = transcode_command(Path::new("source.bin"), Path::new("song.mp3.part"));
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(&args[args.len() - 3..], ["-f", "mp3", "song.mp3.part"]);
    }

    #[cfg(unix)]
    #[test]
    fn transcode_respects_cancelled_generation_without_spawning() {
        let dir = temp_dir("transcode-cancel");
        let active_pid = Arc::new(Mutex::new(None));
        let canceled = Arc::new(AtomicBool::new(false));
        let generation = AtomicU64::new(2);
        let err = transcode(
            &dir.join("in.bin"),
            &dir.join("out.mp3"),
            &active_pid,
            &canceled,
            (&generation, 1),
        )
        .unwrap_err();
        assert_eq!(err, "canceled");
        assert!(active_pid.lock().unwrap().is_none());
        let _ = fs::remove_dir_all(dir);
    }
}
