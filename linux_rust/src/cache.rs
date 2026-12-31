//! Persistent recent/played mix cache (JSONL) and playback session (JSON).

use crate::types::{RepeatMode, ShuffleState, SourceMode, Track};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
#[cfg(test)]
use std::io::Write;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_ENTRIES: usize = 200;
const MAX_SPECULATIVE_ENTRIES: usize = 24;
const MAX_SPECULATIVE_BATCH: usize = 5;
const SEARCH_KEEP: usize = 20;
const PLAY_BOOST_SECS: u64 = 600;

pub const YOUTUBE_EXPIRE_SAFETY_MARGIN_SECS: u64 = 120;

pub fn extract_url_expire_ts(url: &str) -> Option<u64> {
    fn digits(value: &str) -> Option<u64> {
        if value.bytes().all(|b| b.is_ascii_digit()) {
            value.parse().ok()
        } else {
            None
        }
    }
    let url = url.split('#').next()?;
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    query
        .split('&')
        .find_map(|p| digits(p.strip_prefix("expire=")?))
        .or_else(|| {
            let mut segments = path.split('/').peekable();
            while let Some(segment) = segments.next() {
                if segment == "expire" {
                    if let Some(ts) = digits(segments.peek()?) {
                        return Some(ts);
                    }
                }
            }
            None
        })
}

pub fn is_stream_url_fresh_at(url: &str, now_ts: u64, margin_secs: u64) -> bool {
    extract_url_expire_ts(url).is_none_or(|exp| exp > now_ts.saturating_add(margin_secs))
}

pub fn is_stream_url_fresh(url: &str) -> bool {
    is_stream_url_fresh_at(url, now_ts(), YOUTUBE_EXPIRE_SAFETY_MARGIN_SECS)
}

fn stream_expiry(url: &str, ttl_deadline: u64) -> u64 {
    extract_url_expire_ts(url).map_or(ttl_deadline, |exp| {
        ttl_deadline.min(exp.saturating_sub(YOUTUBE_EXPIRE_SAFETY_MARGIN_SECS))
    })
}

fn usable_stream(url: &str, expires_ts: u64, now: u64) -> bool {
    now < expires_ts
        && !url.is_empty()
        && is_stream_url_fresh_at(url, now, YOUTUBE_EXPIRE_SAFETY_MARGIN_SECS)
}

fn now_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSession {
    pub track: Track,
    #[serde(deserialize_with = "deserialize_position_secs")]
    pub position_secs: f64,
}

impl PartialEq for SavedSession {
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (&self.track, &other.track);
        self.position_secs == other.position_secs
            && a.id == b.id
            && a.title == b.title
            && a.artist == b.artist
            && a.url == b.url
            && a.art_url == b.art_url
            && a.duration == b.duration
            && a.source == b.source
            && a.channel_id == b.channel_id
            && a.channel_url == b.channel_url
    }
}

fn sanitize_position_secs(pos: f64) -> f64 {
    if pos.is_finite() {
        pos.max(0.0)
    } else {
        0.0
    }
}

fn deserialize_position_secs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    // serde_json encodes NaN and infinities as null.
    let pos = Option::<f64>::deserialize(d)?.unwrap_or_default();
    Ok(sanitize_position_secs(pos))
}

pub fn default_session_path() -> PathBuf {
    TrackCache::default_dir().join("session.json")
}

#[allow(dead_code)]
pub fn load_session() -> Option<SavedSession> {
    load_session_from(&default_session_path())
}

pub fn load_session_from(path: &Path) -> Option<SavedSession> {
    let session: SavedSession = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    if session.track.url.is_empty() && session.track.id.is_empty() {
        return None;
    }
    Some(session)
}

#[allow(dead_code)]
pub fn save_session(track: &Track, position_secs: f64) -> io::Result<()> {
    save_session_to(&default_session_path(), track, position_secs)
}

pub fn save_session_to(path: &Path, track: &Track, position_secs: f64) -> io::Result<()> {
    crate::fs_safe::atomic_write_json(
        path,
        &SavedSession {
            track: track.clone(),
            position_secs: sanitize_position_secs(position_secs),
        },
        false,
        false,
    )
}

#[allow(dead_code)]
pub fn clear_session() -> io::Result<()> {
    clear_session_at(&default_session_path())
}

pub fn clear_session_at(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedTrack {
    pub track: Track,
    #[serde(default)]
    pub last_query: String,
    #[serde(default)]
    pub last_used_ts: u64,
    #[serde(default)]
    pub play_count: u32,
    #[serde(default)]
    pub stream_url: String,
    #[serde(default)]
    pub stream_expires_ts: u64,
    #[serde(default)]
    pub stream_user_agent: Option<String>,
    #[serde(default)]
    pub stream_referer: Option<String>,
    #[serde(default)]
    pub stream_duration_secs: Option<u64>,
    #[serde(default)]
    pub container_fmt: Option<String>,
    #[serde(default)]
    pub client_idx: Option<u8>,
}

impl CachedTrack {
    fn score(&self) -> u64 {
        self.last_used_ts
            .saturating_add((self.play_count as u64).saturating_mul(PLAY_BOOST_SECS))
    }
}

#[derive(Debug, Clone)]
pub struct TrackCache {
    dir: PathBuf,
    entries: Vec<CachedTrack>,
    speculative: Vec<(Track, crate::search::ResolvedStream, u64)>,
}

impl TrackCache {
    pub fn new_in_dir(dir: PathBuf) -> Self {
        Self {
            dir,
            entries: Vec::new(),
            speculative: Vec::new(),
        }
    }

    pub fn load_in_dir(dir: PathBuf) -> Self {
        let mut cache = Self::new_in_dir(dir);
        if let Ok(file) = File::open(cache.path()) {
            for line in BufReader::new(file).lines() {
                let Ok(line) = line else { break };
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Ok(entry) = serde_json::from_str(line) {
                    cache.entries.push(entry);
                }
            }
        }
        cache.enforce_cap();
        cache
    }

    pub fn load_default() -> Self {
        Self::load_in_dir(Self::default_dir())
    }

    fn default_dir() -> PathBuf {
        #[cfg(windows)]
        let base = std::env::var_os("LOCALAPPDATA")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        #[cfg(windows)]
        return base.join("flyplayer");
        #[cfg(unix)]
        crate::config::user_config_dir()
    }

    fn path(&self) -> PathBuf {
        self.dir.join("recent_cache.jsonl")
    }

    pub fn save(&self) -> io::Result<()> {
        let mut buf = Vec::new();
        for entry in &self.entries {
            serde_json::to_writer(&mut buf, entry)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            buf.push(b'\n');
        }
        crate::fs_safe::atomic_write_bytes(&self.path(), &buf)
    }

    fn upsert(&mut self, track: &Track, ts: u64) -> &mut CachedTrack {
        if let Some(i) = self
            .entries
            .iter()
            .position(|e| e.track.identity_eq(track))
        {
            let entry = &mut self.entries[i];
            let prev_channel_id = entry.track.channel_id.take();
            let prev_channel_url = entry.track.channel_url.take();
            entry.track = track.clone();
            if entry.track.channel_id.is_none() {
                entry.track.channel_id = prev_channel_id;
            }
            if entry.track.channel_url.is_none() {
                entry.track.channel_url = prev_channel_url;
            }
            entry.last_used_ts = ts;
            return entry;
        }
        self.entries.push(CachedTrack {
            track: track.clone(),
            last_query: String::new(),
            last_used_ts: ts,
            play_count: 0,
            stream_url: String::new(),
            stream_expires_ts: 0,
            stream_user_agent: None,
            stream_referer: None,
            stream_duration_secs: None,
            container_fmt: None,
            client_idx: None,
        });
        self.entries.last_mut().expect("just pushed")
    }

    pub fn record_search_results(&mut self, source: SourceMode, query: &str, tracks: &[Track]) {
        let now = now_ts();
        let query = crate::search::normalize_cache_query(query);
        for (i, track) in tracks.iter().take(SEARCH_KEEP).enumerate() {
            let mut track = track.clone();
            if track.source.is_empty() {
                track.source = source.as_str().to_string();
            }
            let ts = now.saturating_sub(i as u64);
            let entry = self.upsert(&track, ts);
            entry.last_query = query.clone();
        }
        self.prune_query(&query, SEARCH_KEEP);
        self.enforce_cap();
    }

    pub fn record_play(&mut self, track: &Track) {
        let promoted = self
            .speculative
            .iter()
            .position(|(t, _, _)| t.identity_eq(track))
            .map(|i| self.speculative.remove(i));
        let now = now_ts();
        let entry = self.upsert(track, now);
        entry.play_count = entry.play_count.saturating_add(1);
        if let Some((_, stream, expires_ts)) = promoted {
            if usable_stream(&stream.url, expires_ts, now) {
                entry.stream_url = stream.url;
                entry.stream_user_agent = stream.user_agent;
                entry.stream_referer = stream.referer;
                entry.stream_duration_secs = stream.duration_secs;
                entry.container_fmt = stream.container_fmt;
                entry.client_idx = stream.client_idx;
                entry.stream_expires_ts = expires_ts;
            }
        }
        self.enforce_cap();
    }

    pub fn entries(&self) -> &[CachedTrack] {
        &self.entries
    }

    pub fn set_resolved_stream(
        &mut self,
        track: &Track,
        stream: crate::search::ResolvedStream,
        ttl_secs: u64,
    ) {
        if stream.is_live {
            self.invalidate(&track.url);
            return;
        }
        self.speculative.retain(|(t, _, _)| !t.identity_eq(track));
        let now = now_ts();
        let entry = if let Some(i) = self
            .entries
            .iter()
            .position(|e| e.track.identity_eq(track))
        {
            &mut self.entries[i]
        } else {
            if self.entries.len() >= MAX_ENTRIES {
                // Evict lowest-scoring existing entry before inserting so a new
                // prefetched entry (last_used_ts = 0) does not immediately self-evict.
                self.entries.sort_by(|a, b| a.score().cmp(&b.score()));
                let excess = self.entries.len() + 1 - MAX_ENTRIES;
                self.entries.drain(0..excess);
            }
            self.upsert(track, 0)
        };
        entry.stream_url = stream.url;
        entry.stream_user_agent = stream.user_agent;
        entry.stream_referer = stream.referer;
        entry.stream_duration_secs = stream.duration_secs;
        entry.container_fmt = stream.container_fmt;
        entry.client_idx = stream.client_idx;
        entry.stream_expires_ts = stream_expiry(&entry.stream_url, now.saturating_add(ttl_secs));
    }

    pub fn set_speculative_stream(
        &mut self,
        track: &Track,
        stream: crate::search::ResolvedStream,
        ttl_secs: u64,
    ) {
        if stream.is_live {
            self.invalidate(&track.url);
            return;
        }
        let now = now_ts();
        let expires_ts = stream_expiry(&stream.url, now.saturating_add(ttl_secs));
        if let Some(entry) = self.entries.iter_mut().find(|e| e.track.identity_eq(track)) {
            entry.stream_url = stream.url;
            entry.stream_user_agent = stream.user_agent;
            entry.stream_referer = stream.referer;
            entry.stream_duration_secs = stream.duration_secs;
            entry.container_fmt = stream.container_fmt;
            entry.client_idx = stream.client_idx;
            entry.stream_expires_ts = expires_ts;
            self.speculative.retain(|(t, _, _)| !t.identity_eq(track));
            return;
        }
        if let Some(pos) = self
            .speculative
            .iter()
            .position(|(t, _, _)| t.identity_eq(track))
        {
            self.speculative.remove(pos);
        }
        if self.speculative.len() >= MAX_SPECULATIVE_ENTRIES {
            self.speculative.retain(|(_, _, exp)| now < *exp);
        }
        if self.speculative.len() >= MAX_SPECULATIVE_ENTRIES {
            self.speculative.remove(0);
        }
        self.speculative.push((track.clone(), stream, expires_ts));
    }

    pub fn get_fresh_resolved_stream(
        &self,
        track: &Track,
    ) -> Option<crate::search::ResolvedStream> {
        let now = now_ts();
        if let Some(entry) = self.entries.iter().find(|e| e.track.identity_eq(track)) {
            if usable_stream(&entry.stream_url, entry.stream_expires_ts, now) {
                return Some(crate::search::ResolvedStream {
                    url: entry.stream_url.clone(),
                    user_agent: entry.stream_user_agent.clone(),
                    referer: entry.stream_referer.clone(),
                    duration_secs: entry.stream_duration_secs,
                    container_fmt: entry.container_fmt.clone(),
                    client_idx: entry.client_idx,
                    is_live: false,
                });
            }
        }
        let (_, stream, expires_ts) = self
            .speculative
            .iter()
            .find(|(t, _, _)| t.identity_eq(track))?;
        if !usable_stream(&stream.url, *expires_ts, now) {
            return None;
        }
        Some(stream.clone())
    }

    pub fn invalidate(&mut self, key: &str) {
        for entry in &mut self.entries {
            if entry.track.url == key || entry.track.id == key || entry.stream_url == key {
                entry.stream_url.clear();
                entry.stream_expires_ts = 0;
                entry.stream_user_agent = None;
                entry.stream_referer = None;
                entry.stream_duration_secs = None;
                entry.container_fmt = None;
                entry.client_idx = None;
            }
        }
        self.speculative
            .retain(|(t, s, _)| !(t.url == key || t.id == key || s.url == key));
    }

    pub fn recent_tracks(&self, limit: usize) -> Vec<Track> {
        let mut hits: Vec<_> = self.entries.iter().collect();
        hits.sort_by_key(|e| std::cmp::Reverse((e.last_used_ts, e.play_count)));
        hits.into_iter()
            .take(limit)
            .map(|e| e.track.clone())
            .collect()
    }

    pub fn recent_mix(&self, source: SourceMode, limit: usize) -> Vec<Track> {
        let mut hits: Vec<&CachedTrack> = self
            .entries
            .iter()
            .filter(|e| SourceMode::from_str_lossy(&e.track.source) == source)
            .collect();
        hits.sort_by(|a, b| b.score().cmp(&a.score()));
        hits.into_iter()
            .take(limit)
            .map(|e| e.track.clone())
            .collect()
    }

    pub fn top_prefetch_candidates(&self, source: SourceMode, count: usize) -> Vec<Track> {
        let mut hits: Vec<&CachedTrack> = self
            .entries
            .iter()
            .filter(|e| {
                SourceMode::from_str_lossy(&e.track.source) == source
                    && self.get_fresh_resolved_stream(&e.track).is_none()
            })
            .collect();
        hits.sort_by(|a, b| b.score().cmp(&a.score()));
        hits.into_iter()
            .take(count)
            .map(|e| e.track.clone())
            .collect()
    }

    fn prune_query(&mut self, query: &str, limit: usize) {
        let query = crate::search::normalize_cache_query(query);
        let mut count = self
            .entries
            .iter()
            .filter(|e| e.last_query == query)
            .count();
        while count > limit {
            let mut idxs: Vec<usize> = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.last_query == query)
                .map(|(i, _)| i)
                .collect();
            idxs.sort_by_key(|&i| (self.entries[i].last_used_ts, self.entries[i].play_count));
            self.entries.remove(idxs[0]);
            count -= 1;
        }
    }

    fn enforce_cap(&mut self) {
        if self.entries.len() <= MAX_ENTRIES {
            return;
        }
        // Stable sort: equal scores keep insertion order, so the oldest go first.
        self.entries.sort_by(|a, b| a.score().cmp(&b.score()));
        let excess = self.entries.len() - MAX_ENTRIES;
        self.entries.drain(0..excess);
    }
}

pub fn is_remote_stream_track(track: &Track) -> bool {
    !track.source.eq_ignore_ascii_case("local")
        && (track.url.starts_with("http://") || track.url.starts_with("https://"))
}

/// Returns the next track to play on TrackFinished (Up-Next -> Shuffle -> RepeatMode),
/// including local tracks and tracks with already-cached stream URLs.
pub fn peek_next_playback_track<'a>(
    up_next: &'a [Track],
    queue: &'a [Track],
    shuffle: &ShuffleState,
    repeat_mode: RepeatMode,
    playing_index: Option<usize>,
) -> Option<&'a Track> {
    if repeat_mode == RepeatMode::One {
        return None;
    }
    up_next.first().or_else(|| {
        shuffle
            .peek_next_on_finish(repeat_mode, playing_index, queue.len())
            .and_then(|idx| queue.get(idx))
    })
}

/// Selects the next stream track to pre-warm (Up-Next -> Shuffle -> RepeatMode),
/// skipping Local tracks and tracks that already have a fresh stream URL.
pub fn select_next_prewarm_track<'a>(
    up_next: &'a [Track],
    queue: &'a [Track],
    shuffle: &ShuffleState,
    repeat_mode: RepeatMode,
    playing_index: Option<usize>,
    cache: &TrackCache,
) -> Option<&'a Track> {
    let candidate =
        peek_next_playback_track(up_next, queue, shuffle, repeat_mode, playing_index)?;
    if !is_remote_stream_track(candidate) || cache.get_fresh_resolved_stream(candidate).is_some() {
        return None;
    }
    Some(candidate)
}

/// Single-slot, generation-cancelled background stream URL pre-warmer.
pub struct PrewarmManager {
    gen: Arc<AtomicU64>,
    speculative_gen: Arc<AtomicU64>,
    active_pid: Arc<Mutex<Option<u32>>>,
}

impl Default for PrewarmManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PrewarmManager {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl PrewarmManager {
    pub fn new() -> Self {
        Self {
            gen: Arc::new(AtomicU64::new(0)),
            speculative_gen: Arc::new(AtomicU64::new(0)),
            active_pid: Arc::new(Mutex::new(None)),
        }
    }

    pub fn cancel_speculative(&self) {
        self.speculative_gen.fetch_add(1, Ordering::SeqCst);
    }

    pub fn cancel(&self) {
        self.gen.fetch_add(1, Ordering::SeqCst);
        self.speculative_gen.fetch_add(1, Ordering::SeqCst);
        crate::child_guard::cancel_async(&self.active_pid);
    }

    pub fn schedule_speculative<F>(&self, tracks: Vec<Track>, on_resolved: F)
    where
        F: Fn(Track, crate::search::ResolvedStream) + Send + Sync + 'static,
    {
        self.cancel_speculative();
        let batch: Vec<Track> = tracks
            .into_iter()
            .filter(is_remote_stream_track)
            .take(MAX_SPECULATIVE_BATCH)
            .collect();
        if batch.is_empty() {
            return;
        }
        let gen = self.speculative_gen.load(Ordering::SeqCst);
        let gen_ref = Arc::clone(&self.speculative_gen);
        let _ = std::thread::Builder::new()
            .name("speculative-prewarm".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                for track in batch {
                    if gen_ref.load(Ordering::SeqCst) != gen {
                        break;
                    }
                    if let Some(resolved) =
                        crate::search::try_resolve_fast_only(&track.url, Some((&gen_ref, gen)))
                    {
                        if gen_ref.load(Ordering::SeqCst) != gen {
                            break;
                        }
                        on_resolved(track, resolved);
                    }
                }
                crate::types::trim_allocator();
            });
    }

    pub fn schedule_resolved<F>(&self, track: Track, on_resolved: F)
    where
        F: FnOnce(Track, crate::search::ResolvedStream) + Send + 'static,
    {
        self.cancel();
        let gen = self.gen.load(Ordering::SeqCst);
        let gen_ref = Arc::clone(&self.gen);
        let pid_ref = Arc::clone(&self.active_pid);

        let _ = std::thread::Builder::new()
            .name("prewarm-worker".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                if gen_ref.load(Ordering::SeqCst) != gen {
                    return;
                }
                let res = crate::search::resolve_stream_with_generation(
                    0,
                    &track.url,
                    &pid_ref,
                    Some((&gen_ref, gen)),
                );
                if gen_ref.load(Ordering::SeqCst) == gen {
                    if let Ok(resolved) = res {
                        on_resolved(track, resolved);
                    }
                }
                crate::types::trim_allocator();
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn prewarm_cancel_bumps_generations_and_keeps_pid_until_reaped() {
        use crate::child_guard::{ChildGuard, StderrMode};
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let manager = PrewarmManager::new();
        manager.gen.store(7, Ordering::SeqCst);
        manager.speculative_gen.store(11, Ordering::SeqCst);
        let mut command = Command::new("sh");
        command
            .args(["-c", "trap '' TERM; printf 'ready\\n'; exec sleep 30"])
            .stdout(Stdio::piped());
        let mut child = ChildGuard::spawn(
            &mut command,
            Some(Arc::clone(&manager.active_pid)),
            None,
            StderrMode::Null,
        )
        .unwrap();
        let mut ready = String::new();
        BufReader::new(child.take_stdout().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        let start = Instant::now();
        manager.cancel();
        assert!(start.elapsed() < Duration::from_millis(100));
        assert_eq!(manager.gen.load(Ordering::SeqCst), 8);
        assert_eq!(manager.speculative_gen.load(Ordering::SeqCst), 12);
        assert_eq!(*manager.active_pid.lock().unwrap(), Some(child.id()));
        let status = child
            .wait_with_timeout(
                Duration::from_secs(3),
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("cancel must terminate the child");
        assert!(!status.success());
        assert_eq!(*manager.active_pid.lock().unwrap(), None);
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let nanos = now_ts() as u128 * 1_000_000_000
            + SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos() as u128;
        let dir = std::env::temp_dir().join(format!(
            "flyplayer_cache_{}_{}_{}",
            tag,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn track(id: &str, source: SourceMode) -> Track {
        Track {
            id: id.to_string(),
            title: format!("title {id}"),
            artist: "artist".to_string(),
            url: format!("https://example.test/{id}"),
            art_url: String::new(),
            duration: 60,
            source: source.as_str().to_string(),
            ..Track::default()
        }
    }

    fn resolved_stream(url: &str) -> crate::search::ResolvedStream {
        crate::search::ResolvedStream {
            url: url.to_string(),
            ..Default::default()
        }
    }

    fn entry(track: Track, ts: u64, plays: u32) -> CachedTrack {
        CachedTrack {
            track,
            last_query: String::new(),
            last_used_ts: ts,
            play_count: plays,
            stream_url: String::new(),
            stream_expires_ts: 0,
            stream_user_agent: None,
            stream_referer: None,
            stream_duration_secs: None,
            container_fmt: None,
            client_idx: None,
        }
    }

    #[test]
    fn saved_session_roundtrip_and_clear() {
        let dir = tmp_dir("session");
        let path = dir.join("nested/session.json");
        let expected = SavedSession {
            track: Track {
                art_url: "https://example.test/art".into(),
                channel_id: Some("UC1".into()),
                channel_url: Some("https://example.test/channel/UC1".into()),
                ..track("1", SourceMode::YouTube)
            },
            position_secs: 12.75,
        };
        save_session_to(&path, &expected.track, expected.position_secs).unwrap();
        let loaded = load_session_from(&path).unwrap();
        assert_eq!(loaded.track.id, "1");
        assert_eq!(loaded.position_secs, 12.75);
        assert_eq!(loaded, expected);
        clear_session_at(&path).unwrap();
        assert_eq!(load_session_from(&path), None);
        clear_session_at(&path).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saved_session_clamps_invalid_positions() {
        let dir = tmp_dir("session_positions");
        let path = dir.join("session.json");
        let song = track("1", SourceMode::YouTube);
        for pos in [f64::NAN, f64::NEG_INFINITY, f64::INFINITY, -5.0] {
            save_session_to(&path, &song, pos).unwrap();
            let raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(raw["position_secs"].as_f64(), Some(0.0));

            let unsanitized = serde_json::json!({"track": song, "position_secs": pos});
            fs::write(&path, unsanitized.to_string()).unwrap();
            assert_eq!(load_session_from(&path).unwrap().position_secs, 0.0);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saved_session_rejects_empty_track_and_corrupt_json() {
        let dir = tmp_dir("session_invalid");
        let path = dir.join("session.json");
        save_session_to(&path, &Track::default(), 1.0).unwrap();
        assert_eq!(load_session_from(&path), None);
        fs::write(&path, "{broken").unwrap();
        assert_eq!(load_session_from(&path), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saved_session_atomic_write_leaves_no_tmp_file() {
        let dir = tmp_dir("session_atomic");
        let path = dir.join("session.json");
        let song = track("", SourceMode::YouTube);
        save_session_to(&path, &song, 1.0).unwrap();
        save_session_to(&path, &song, 2.0).unwrap();
        assert_eq!(load_session_from(&path).unwrap().position_secs, 2.0);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn jsonl_roundtrip() {
        let dir = tmp_dir("roundtrip");
        let song = track("1", SourceMode::YouTube);
        let mut cache = TrackCache::new_in_dir(dir.clone());
        cache.record_search_results(SourceMode::YouTube, "lofi", &[song.clone()]);
        cache.record_play(&song);
        cache.set_resolved_stream(&song, resolved_stream("https://stream.test/1"), 3600);
        cache.save().unwrap();

        let loaded = TrackCache::load_in_dir(dir.clone());
        assert_eq!(loaded.entries.len(), 1);
        let loaded_entry = &loaded.entries[0];
        assert_eq!(loaded_entry.track.id, "1");
        assert_eq!(loaded_entry.last_query, "lofi");
        assert_eq!(loaded_entry.play_count, 1);
        assert_eq!(loaded_entry.stream_url, "https://stream.test/1");
        assert_eq!(
            loaded.get_fresh_resolved_stream(&song),
            Some(resolved_stream("https://stream.test/1"))
        );

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn live_streams_are_never_reused_as_finite_inputs() {
        let mut cache = TrackCache::new_in_dir(Default::default());
        let song = track("live", SourceMode::YouTube);
        let mut stream = resolved_stream("https://stream.test/live");
        cache.set_resolved_stream(&song, stream.clone(), 3600);
        stream.is_live = true;
        cache.set_speculative_stream(&song, stream.clone(), 3600);
        assert!(cache.get_fresh_resolved_stream(&song).is_none());
        cache.set_resolved_stream(&song, stream, 3600);
        assert!(cache.get_fresh_resolved_stream(&song).is_none());
    }

    #[test]
    fn resolved_stream_jsonl_roundtrip_and_legacy_defaults() {
        let dir = tmp_dir("resolved_roundtrip");
        let song = track("headers", SourceMode::YouTube);
        let legacy_song = track("legacy", SourceMode::SoundCloud);
        let stream = crate::search::ResolvedStream {
            url: "https://stream.test/audio".into(),
            user_agent: Some("Player UA".into()),
            referer: Some("https://youtube.com/".into()),
            duration_secs: Some(213),
            container_fmt: Some("matroska".into()),
            client_idx: Some(3),
            is_live: false,
        };
        let mut cache = TrackCache::new_in_dir(dir.clone());
        cache.set_resolved_stream(&song, stream.clone(), 3600);
        cache.save().unwrap();
        let legacy = serde_json::json!({
            "track": legacy_song, "stream_url": "https://stream.test/legacy",
            "stream_expires_ts": now_ts() + 3600
        });
        writeln!(
            fs::OpenOptions::new()
                .append(true)
                .open(cache.path())
                .unwrap(),
            "{legacy}"
        )
        .unwrap();

        let loaded = TrackCache::load_in_dir(dir.clone());
        assert_eq!(loaded.entries.len(), 2);
        assert_eq!(
            loaded.get_fresh_resolved_stream(&song),
            Some(stream.clone())
        );
        let legacy_stream = crate::search::ResolvedStream {
            url: "https://stream.test/legacy".into(),
            ..Default::default()
        };
        assert_eq!(
            loaded.get_fresh_resolved_stream(&legacy_song),
            Some(legacy_stream.clone())
        );
        loaded.save().unwrap();
        let mut reloaded = TrackCache::load_in_dir(dir.clone());
        assert_eq!(reloaded.get_fresh_resolved_stream(&song), Some(stream));
        assert_eq!(
            reloaded.get_fresh_resolved_stream(&legacy_song),
            Some(legacy_stream)
        );

        reloaded.set_resolved_stream(&song, resolved_stream("https://stream.test/replaced"), 3600);
        assert_eq!(
            reloaded.get_fresh_resolved_stream(&song),
            Some(crate::search::ResolvedStream {
                url: "https://stream.test/replaced".into(),
                ..Default::default()
            })
        );
        reloaded.set_resolved_stream(&song, resolved_stream("https://stream.test/expired"), 0);
        assert!(reloaded.get_fresh_resolved_stream(&song).is_none());
        reloaded.set_resolved_stream(&song, resolved_stream(""), 3600);
        assert!(reloaded.get_fresh_resolved_stream(&song).is_none());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn invalidate_clears_all_matching_streams_and_preserves_tracks() {
        let dir = tmp_dir("invalidate");
        let mut cache = TrackCache::new_in_dir(dir.clone());
        let by_id = track("key", SourceMode::YouTube);
        let mut by_url = track("url", SourceMode::YouTube);
        by_url.url = "key".into();
        let by_stream = track("stream", SourceMode::YouTube);
        let untouched = track("other", SourceMode::SoundCloud);
        for song in [&by_id, &by_url, &by_stream, &untouched] {
            cache.record_play(song);
            cache.set_resolved_stream(
                song,
                crate::search::ResolvedStream {
                    url: if song.id == "stream" {
                        "key".into()
                    } else {
                        format!("https://stream.test/{}", song.id)
                    },
                    user_agent: Some("UA".into()),
                    referer: Some("https://youtube.com/".into()),
                    duration_secs: Some(60),
                    container_fmt: None,
                    client_idx: None,
                    is_live: false,
                },
                3600,
            );
        }
        let untouched_stream = cache.get_fresh_resolved_stream(&untouched);
        cache.invalidate("missing");
        assert_eq!(
            cache
                .entries
                .iter()
                .filter(|e| !e.stream_url.is_empty())
                .count(),
            4
        );
        cache.invalidate("key");
        assert_eq!(cache.entries.len(), 4);
        for song in [&by_id, &by_url, &by_stream] {
            let entry = cache
                .entries
                .iter()
                .find(|e| e.track.identity_eq(song))
                .unwrap();
            assert!(entry.stream_url.is_empty());
            assert_eq!(entry.stream_expires_ts, 0);
            assert_eq!(entry.stream_user_agent, None);
            assert_eq!(entry.stream_referer, None);
            assert_eq!(entry.stream_duration_secs, None);
            assert_eq!(entry.play_count, 1);
            assert!(cache.get_fresh_resolved_stream(song).is_none());
        }
        assert_eq!(
            cache.get_fresh_resolved_stream(&untouched),
            untouched_stream
        );
        cache.invalidate("key");
        assert_eq!(cache.entries.len(), 4);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn dedup_by_id_and_url() {
        let dir = tmp_dir("dedup");
        let mut cache = TrackCache::new_in_dir(dir.clone());
        let a = track("a", SourceMode::YouTube);
        let b = track("b", SourceMode::YouTube);

        cache.record_search_results(SourceMode::YouTube, "q1", &[a.clone(), b.clone()]);
        cache.record_search_results(SourceMode::YouTube, "q2", &[a.clone()]);
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(
            cache
                .entries
                .iter()
                .find(|e| e.track.id == "a")
                .unwrap()
                .last_query,
            "q2"
        );

        cache.record_play(&a);
        cache.record_search_results(SourceMode::YouTube, "q3", &[a.clone()]);
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(
            cache
                .entries
                .iter()
                .find(|e| e.track.id == "a")
                .unwrap()
                .play_count,
            1
        );

        // Empty ids fall back to url identity.
        let mut by_url_1 = track("", SourceMode::YouTube);
        by_url_1.url = "https://example.test/same".to_string();
        let mut by_url_2 = by_url_1.clone();
        by_url_2.title = "different title".to_string();
        cache.record_search_results(SourceMode::YouTube, "q4", &[by_url_1, by_url_2]);
        assert_eq!(cache.entries.len(), 3);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn caps_at_max_entries() {
        let dir = tmp_dir("cap");
        let mut cache = TrackCache::new_in_dir(dir.clone());
        for i in 0..(MAX_ENTRIES + 5) {
            cache.record_play(&track(&i.to_string(), SourceMode::YouTube));
        }
        assert_eq!(cache.entries.len(), MAX_ENTRIES);
        assert!(!cache.entries.iter().any(|e| e.track.id == "0"));
        assert!(cache
            .entries
            .iter()
            .any(|e| e.track.id == (MAX_ENTRIES + 4).to_string()));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn stream_url_expires() {
        let dir = tmp_dir("ttl");
        let song = track("ttl", SourceMode::SoundCloud);
        let mut cache = TrackCache::new_in_dir(dir.clone());

        cache.set_resolved_stream(&song, resolved_stream("https://stream.test/old"), 0);
        assert_eq!(cache.get_fresh_resolved_stream(&song), None);
        let prefetch = cache.top_prefetch_candidates(SourceMode::SoundCloud, 10);
        assert_eq!(prefetch.len(), 1);
        assert_eq!(prefetch[0].id, song.id);

        cache.set_resolved_stream(&song, resolved_stream("https://stream.test/fresh"), 3600);
        assert_eq!(
            cache.get_fresh_resolved_stream(&song),
            Some(resolved_stream("https://stream.test/fresh"))
        );
        assert!(cache
            .top_prefetch_candidates(SourceMode::SoundCloud, 10)
            .is_empty());

        cache.entries[0].stream_expires_ts = now_ts().saturating_sub(1);
        assert_eq!(cache.get_fresh_resolved_stream(&song), None);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn recent_tracks_orders_across_sources_and_limits_results() {
        let mut cache = TrackCache::new_in_dir(PathBuf::new());
        cache.entries = vec![
            entry(track("old", SourceMode::YouTube), 100, 10),
            entry(track("less", SourceMode::SoundCloud), 200, 1),
            entry(track("more", SourceMode::YouTube), 200, 2),
            entry(track("newest", SourceMode::Local), 300, 0),
        ];

        let recent = cache.recent_tracks(3);
        let ids: Vec<&str> = recent.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["newest", "more", "less"]);
        assert!(cache.recent_tracks(0).is_empty());
    }

    #[test]
    fn recent_mix_order_and_source() {
        let dir = tmp_dir("mix");
        let mut cache = TrackCache::new_in_dir(dir.clone());
        cache.entries = vec![
            entry(track("old", SourceMode::YouTube), 1_000, 0),
            entry(track("boosted", SourceMode::YouTube), 500, 2),
            entry(track("middle", SourceMode::YouTube), 900, 0),
            entry(track("sc", SourceMode::SoundCloud), 5_000, 0),
        ];

        let mix = cache.recent_mix(SourceMode::YouTube, 10);
        let ids: Vec<&str> = mix.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["boosted", "old", "middle"]);

        let limited = cache.recent_mix(SourceMode::YouTube, 2);
        let ids: Vec<&str> = limited.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["boosted", "old"]);

        assert_eq!(cache.recent_mix(SourceMode::SoundCloud, 10).len(), 1);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn stream_expire_formats_and_strict_safety_margin() {
        for (exp, fresh) in [(999, false), (1119, false), (1120, false), (1121, true)] {
            for suffix in [
                format!("?expire={exp}&x=1"),
                format!("?x=1&expire={exp}"),
                format!("/expire/{exp}/audio"),
            ] {
                let url = format!("https://cdn.test/a{suffix}");
                assert_eq!(extract_url_expire_ts(&url), Some(exp));
                assert_eq!(
                    is_stream_url_fresh_at(&url, 1000, YOUTUBE_EXPIRE_SAFETY_MARGIN_SECS),
                    fresh
                );
            }
        }
        assert!(is_stream_url_fresh("https://example.test/audio"));
        assert_eq!(
            extract_url_expire_ts("https://a/?expire=12x#&expire=1"),
            None
        );
    }

    #[test]
    fn expiry_caps_and_rechecks_cached_and_speculative_streams() {
        let mut cache = TrackCache::new_in_dir(PathBuf::new());
        let a = track("a", SourceMode::YouTube);
        let b = track("b", SourceMode::YouTube);
        let exp = now_ts() + 119;
        let stream = resolved_stream(&format!("https://cdn.test/?expire={exp}"));
        cache.set_resolved_stream(&a, stream.clone(), 3600);
        cache.set_speculative_stream(&b, stream, 3600);
        assert_eq!(cache.entries[0].stream_expires_ts, exp - 120);
        assert_eq!(cache.speculative[0].2, exp - 120);
        // Simulate older cache entries whose stored TTL exceeds URL lifetime.
        cache.entries[0].stream_expires_ts = u64::MAX;
        cache.speculative[0].2 = u64::MAX;
        assert!(cache.get_fresh_resolved_stream(&a).is_none());
        assert!(cache.get_fresh_resolved_stream(&b).is_none());
        cache.record_play(&b);
        assert!(cache
            .entries
            .iter()
            .find(|e| e.track.id == "b")
            .unwrap()
            .stream_url
            .is_empty());
    }

    #[test]
    fn select_next_prewarm_respects_up_next_shuffle_and_repeat() {
        let dir = tmp_dir("prewarm");
        let mut cache = TrackCache::new_in_dir(dir.clone());
        let yt1 = track("yt1", SourceMode::YouTube);
        let mut yt2 = track("yt2", SourceMode::YouTube);
        yt2.url = "https://www.youtube.com/watch?v=yt2".into();
        let mut local_t = track("loc", SourceMode::Local);
        local_t.url = "/music/loc.mp3".into();
        let mut up_next_t = track("up", SourceMode::SoundCloud);
        up_next_t.url = "https://soundcloud.com/a/up".into();

        let queue = vec![yt1.clone(), yt2.clone(), local_t.clone()];
        let shuffle = ShuffleState::default();

        // RepeatMode::One returns None
        assert!(select_next_prewarm_track(&[up_next_t.clone()], &queue, &shuffle, RepeatMode::One, Some(0), &cache).is_none());

        // Up-Next takes priority over main queue
        let up_slice = [up_next_t.clone()];
        let picked = select_next_prewarm_track(&up_slice, &queue, &shuffle, RepeatMode::Off, Some(0), &cache);
        assert_eq!(picked.unwrap().id, "up");

        // Main queue next track
        let picked = select_next_prewarm_track(&[], &queue, &shuffle, RepeatMode::Off, Some(0), &cache);
        assert_eq!(picked.unwrap().id, "yt2");

        let shuffled = ShuffleState {
            enabled: true,
            order: vec![2, 0, 1],
            pos: 1,
        };
        let current = crate::effective_queue_index(None, Some(0), queue.len());
        let picked =
            select_next_prewarm_track(&[], &queue, &shuffled, RepeatMode::All, current, &cache);
        assert_eq!(picked.unwrap().id, "yt2");

        // Local track is skipped
        assert!(select_next_prewarm_track(&[], &queue, &shuffle, RepeatMode::Off, Some(1), &cache).is_none());

        // Already-fresh cached track is skipped
        cache.set_resolved_stream(&yt2, resolved_stream("https://cdn.example/stream"), 3600);
        assert!(select_next_prewarm_track(&[], &queue, &shuffle, RepeatMode::Off, Some(0), &cache).is_none());

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn set_resolved_stream_preserves_last_used_ts_and_recency() {
        let mut cache = TrackCache::new_in_dir(PathBuf::new());
        let older = track("older", SourceMode::YouTube);
        let newer = track("newer", SourceMode::YouTube);
        let unplayed = track("unplayed", SourceMode::YouTube);
        cache.entries = vec![
            entry(older.clone(), 100, 1),
            entry(newer.clone(), 500, 1),
        ];

        cache.set_resolved_stream(&older, resolved_stream("https://cdn.example/older"), 3600);
        cache.set_resolved_stream(&unplayed, resolved_stream("https://cdn.example/unplayed"), 3600);

        let older_entry = cache.entries().iter().find(|e| e.track.id == "older").unwrap();
        assert_eq!(older_entry.last_used_ts, 100);
        let unplayed_entry = cache.entries().iter().find(|e| e.track.id == "unplayed").unwrap();
        assert_eq!(unplayed_entry.last_used_ts, 0);

        let ids: Vec<String> = cache.recent_tracks(3).into_iter().map(|t| t.id).collect();
        assert_eq!(ids, vec!["newer", "older", "unplayed"]);
    }

    #[test]
    fn set_resolved_stream_does_not_self_evict_when_at_cap() {
        let mut cache = TrackCache::new_in_dir(PathBuf::new());
        for i in 0..MAX_ENTRIES {
            cache
                .entries
                .push(entry(track(&format!("t{i}"), SourceMode::YouTube), 100 + i as u64, 1));
        }
        let fresh = track("brand_new", SourceMode::YouTube);
        cache.set_resolved_stream(&fresh, resolved_stream("https://cdn.example/new"), 3600);

        assert_eq!(cache.entries.len(), MAX_ENTRIES);
        assert_eq!(
            cache.get_fresh_resolved_stream(&fresh),
            Some(resolved_stream("https://cdn.example/new"))
        );
        assert!(!cache.entries.iter().any(|e| e.track.id == "t0"));
    }

    #[test]
    fn speculative_stream_isolation_invalidation_and_promotion() {
        let dir = tmp_dir("speculative_isolation");
        let mut cache = TrackCache::new_in_dir(dir.clone());
        let existing = track("existing", SourceMode::YouTube);
        let spec_only = track("spec_only", SourceMode::YouTube);
        cache.entries.push(entry(existing.clone(), 420, 3));

        let mut existing_stream = resolved_stream("https://cdn.example/existing");
        existing_stream.container_fmt = Some("matroska".into());
        cache.set_speculative_stream(&existing, existing_stream.clone(), 3600);
        let e = cache.entries().iter().find(|e| e.track.id == "existing").unwrap();
        assert_eq!(e.last_used_ts, 420);
        assert_eq!(e.play_count, 3);
        assert_eq!(cache.get_fresh_resolved_stream(&existing), Some(existing_stream));

        let spec_stream = resolved_stream("https://cdn.example/spec");
        cache.set_speculative_stream(&spec_only, spec_stream.clone(), 3600);
        assert!(!cache.entries().iter().any(|e| e.track.id == "spec_only"));
        assert!(!cache.recent_tracks(10).iter().any(|t| t.id == "spec_only"));
        assert!(!cache.recent_mix(SourceMode::YouTube, 10).iter().any(|t| t.id == "spec_only"));
        assert_eq!(cache.get_fresh_resolved_stream(&spec_only), Some(spec_stream.clone()));

        cache.save().unwrap();
        let reloaded = TrackCache::load_in_dir(dir.clone());
        assert!(!reloaded.entries().iter().any(|e| e.track.id == "spec_only"));
        assert!(reloaded.get_fresh_resolved_stream(&spec_only).is_none());

        cache.invalidate("spec_only");
        assert!(cache.get_fresh_resolved_stream(&spec_only).is_none());

        cache.set_speculative_stream(&spec_only, spec_stream.clone(), 3600);
        cache.record_play(&spec_only);
        assert!(cache.entries().iter().any(|e| e.track.id == "spec_only"));
        assert!(cache.speculative.is_empty());
        assert_eq!(cache.get_fresh_resolved_stream(&spec_only), Some(spec_stream));

        cache.set_speculative_stream(&track("expired", SourceMode::YouTube), resolved_stream("https://cdn.example/exp"), 0);
        assert!(cache.get_fresh_resolved_stream(&track("expired", SourceMode::YouTube)).is_none());

        for i in 0..(MAX_SPECULATIVE_ENTRIES + 5) {
            cache.set_speculative_stream(
                &track(&format!("s{i}"), SourceMode::YouTube),
                resolved_stream(&format!("https://cdn.example/s{i}")),
                3600,
            );
        }
        assert!(cache.speculative.len() <= MAX_SPECULATIVE_ENTRIES);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn prewarm_schedule_speculative_cancels_without_touching_playback_gen() {
        let mgr = PrewarmManager::new();
        let initial_gen = mgr.gen.load(Ordering::SeqCst);
        let initial_spec = mgr.speculative_gen.load(Ordering::SeqCst);

        mgr.cancel_speculative();
        assert_eq!(mgr.gen.load(Ordering::SeqCst), initial_gen);
        assert_eq!(mgr.speculative_gen.load(Ordering::SeqCst), initial_spec + 1);

        let local = track("local", SourceMode::Local);
        mgr.schedule_speculative(vec![local], |_, _| {});
        assert_eq!(mgr.gen.load(Ordering::SeqCst), initial_gen);
        assert_eq!(mgr.speculative_gen.load(Ordering::SeqCst), initial_spec + 2);
    }

    #[test]
    fn speculative_batch_is_five_and_upsert_preserves_channel_meta() {
        assert_eq!(MAX_SPECULATIVE_BATCH, 5);
        let mut cache = TrackCache::new_in_dir(PathBuf::new());
        let mut rich = track("ch1", SourceMode::YouTube);
        rich.channel_id = Some("UC_KEEP".into());
        rich.channel_url = Some("https://www.youtube.com/channel/UC_KEEP".into());
        cache.upsert(&rich, 100);

        let sparse = track("ch1", SourceMode::YouTube);
        assert_eq!(sparse.channel_id, None);
        cache.upsert(&sparse, 200);
        assert_eq!(cache.entries[0].last_used_ts, 200);
        assert_eq!(cache.entries[0].track.channel_id.as_deref(), Some("UC_KEEP"));
        assert_eq!(
            cache.entries[0].track.channel_url.as_deref(),
            Some("https://www.youtube.com/channel/UC_KEEP")
        );

        let mut updated = track("ch1", SourceMode::YouTube);
        updated.channel_id = Some("UC_NEW".into());
        updated.channel_url = Some("https://www.youtube.com/@new".into());
        cache.upsert(&updated, 300);
        assert_eq!(cache.entries[0].track.channel_id.as_deref(), Some("UC_NEW"));
        assert_eq!(
            cache.entries[0].track.channel_url.as_deref(),
            Some("https://www.youtube.com/@new")
        );
    }
}
