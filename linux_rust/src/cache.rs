//! Persistent recent/played mix cache, stored as newline-delimited JSON.

use crate::types::{RepeatMode, ShuffleState, SourceMode, Track};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_ENTRIES: usize = 200;
const SEARCH_KEEP: usize = 20;
const PLAY_BOOST_SECS: u64 = 600;

fn now_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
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
}

impl TrackCache {
    pub fn new_in_dir(dir: PathBuf) -> Self {
        Self {
            dir,
            entries: Vec::new(),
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
        #[cfg(unix)]
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("flyplayer")
    }

    fn path(&self) -> PathBuf {
        self.dir.join("recent_cache.jsonl")
    }

    pub fn save(&self) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let tmp = self
            .dir
            .join(format!(".recent_cache.jsonl.tmp.{}", std::process::id()));
        {
            let file = File::create(&tmp)?;
            let mut out = BufWriter::new(file);
            for entry in &self.entries {
                serde_json::to_writer(&mut out, entry)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                out.write_all(b"\n")?;
            }
            out.flush()?;
        }
        fs::rename(&tmp, self.path())
    }

    fn upsert(&mut self, track: &Track, ts: u64) -> &mut CachedTrack {
        if let Some(i) = self
            .entries
            .iter()
            .position(|e| e.track.identity_eq(track))
        {
            let entry = &mut self.entries[i];
            entry.track = track.clone();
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
        let entry = self.upsert(track, now_ts());
        entry.play_count = entry.play_count.saturating_add(1);
        self.enforce_cap();
    }

    pub fn set_stream_url(&mut self, track: &Track, stream_url: String, ttl_secs: u64) {
        let now = now_ts();
        let entry = self.upsert(track, now);
        entry.stream_url = stream_url;
        entry.stream_expires_ts = now.saturating_add(ttl_secs);
        self.enforce_cap();
    }

    pub fn get_fresh_stream_url(&self, track: &Track) -> Option<&str> {
        let now = now_ts();
        self.entries
            .iter()
            .find(|e| e.track.identity_eq(track))
            .and_then(|e| {
                if now < e.stream_expires_ts && !e.stream_url.is_empty() {
                    Some(e.stream_url.as_str())
                } else {
                    None
                }
            })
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
                    && self.get_fresh_stream_url(&e.track).is_none()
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
    if repeat_mode == RepeatMode::One {
        return None;
    }
    let candidate = up_next.first().or_else(|| {
        shuffle
            .peek_next_on_finish(repeat_mode, playing_index, queue.len())
            .and_then(|idx| queue.get(idx))
    })?;
    if !is_remote_stream_track(candidate) || cache.get_fresh_stream_url(candidate).is_some() {
        return None;
    }
    Some(candidate)
}

/// Single-slot, generation-cancelled background stream URL pre-warmer.
pub struct PrewarmManager {
    gen: Arc<AtomicU64>,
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
            active_pid: Arc::new(Mutex::new(None)),
        }
    }

    pub fn cancel(&self) {
        self.gen.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut guard) = self.active_pid.lock() {
            if let Some(pid) = guard.take() {
                kill_prewarm_pid(pid);
            }
        }
    }

    pub fn schedule<F>(&self, track: Track, on_resolved: F)
    where
        F: FnOnce(Track, String) + Send + 'static,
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
                let res = crate::search::resolve_stream_url_cancellable(&track.url, &pid_ref);
                if gen_ref.load(Ordering::SeqCst) == gen {
                    if let Ok(resolved) = res {
                        on_resolved(track, resolved);
                    }
                }
                crate::types::trim_allocator();
            });
    }
}

#[cfg(unix)]
fn kill_prewarm_pid(pid: u32) {
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
}

#[cfg(windows)]
fn kill_prewarm_pid(pid: u32) {
    let mut cmd = std::process::Command::new("taskkill");
    crate::types::hide_window(&mut cmd);
    let _ = cmd
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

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
        }
    }

    #[test]
    fn jsonl_roundtrip() {
        let dir = tmp_dir("roundtrip");
        let song = track("1", SourceMode::YouTube);
        let mut cache = TrackCache::new_in_dir(dir.clone());
        cache.record_search_results(SourceMode::YouTube, "lofi", &[song.clone()]);
        cache.record_play(&song);
        cache.set_stream_url(&song, "https://stream.test/1".to_string(), 3600);
        cache.save().unwrap();

        let loaded = TrackCache::load_in_dir(dir.clone());
        assert_eq!(loaded.entries.len(), 1);
        let loaded_entry = &loaded.entries[0];
        assert_eq!(loaded_entry.track.id, "1");
        assert_eq!(loaded_entry.last_query, "lofi");
        assert_eq!(loaded_entry.play_count, 1);
        assert_eq!(loaded_entry.stream_url, "https://stream.test/1");
        assert_eq!(
            loaded.get_fresh_stream_url(&song),
            Some("https://stream.test/1")
        );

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

        cache.set_stream_url(&song, "https://stream.test/old".to_string(), 0);
        assert_eq!(cache.get_fresh_stream_url(&song), None);
        let prefetch = cache.top_prefetch_candidates(SourceMode::SoundCloud, 10);
        assert_eq!(prefetch.len(), 1);
        assert_eq!(prefetch[0].id, song.id);

        cache.set_stream_url(&song, "https://stream.test/fresh".to_string(), 3600);
        assert_eq!(
            cache.get_fresh_stream_url(&song),
            Some("https://stream.test/fresh")
        );
        assert!(cache
            .top_prefetch_candidates(SourceMode::SoundCloud, 10)
            .is_empty());

        cache.entries[0].stream_expires_ts = now_ts().saturating_sub(1);
        assert_eq!(cache.get_fresh_stream_url(&song), None);

        fs::remove_dir_all(dir).ok();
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

        // Local track is skipped
        assert!(select_next_prewarm_track(&[], &queue, &shuffle, RepeatMode::Off, Some(1), &cache).is_none());

        // Already-fresh cached track is skipped
        cache.set_stream_url(&yt2, "https://cdn.example/stream".into(), 3600);
        assert!(select_next_prewarm_track(&[], &queue, &shuffle, RepeatMode::Off, Some(0), &cache).is_none());

        fs::remove_dir_all(dir).ok();
    }
}
