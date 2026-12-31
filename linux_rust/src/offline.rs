use std::collections::{BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io;
#[cfg(test)]
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::search::{self, ResolvedStream};
use crate::types::{ trim_allocator, Playlist, Track};

#[cfg(test)]
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub fn default_offline_dir() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    #[cfg(unix)]
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from(".local/share"));
    base.join("flyplayer/offline")
}

pub fn track_key(track: &Track) -> &str {
    if track.url.trim().is_empty() {
        track.id.trim()
    } else {
        track.url.trim()
    }
}

fn stable_hash(key: &str) -> String {
    let hash = key
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
    format!("{hash:016x}_{}", key.len())
}

#[derive(Clone, Serialize, Deserialize)]
struct OfflineEntry {
    hash: String,
    file_name: String,
    ext: String,
    size_bytes: u64,
    playlists: BTreeSet<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Index {
    version: u32,
    entries: HashMap<String, OfflineEntry>,
}

impl Default for Index {
    fn default() -> Self {
        Self {
            version: 1,
            entries: HashMap::new(),
        }
    }
}

#[derive(Clone)]
pub struct OfflineStore {
    dir: PathBuf,
    index: Arc<OnceLock<Mutex<Index>>>,
    index_present: Arc<OnceLock<bool>>,
    mutation: Arc<Mutex<()>>,
    clearing: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct PlaylistOfflineStats {
    pub cached: usize,
    pub pinned: usize,
    pub downloadable: usize,
    pub is_fully_offline: bool,
    pub is_partially_offline: bool,
}

impl OfflineEntry {
    fn complete(&self, dir: &Path) -> bool {
        self.size_bytes > 0 && fs::metadata(dir.join(&self.file_name))
            .is_ok_and(|meta| meta.is_file() && meta.len() == self.size_bytes)
    }
}

fn valid_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.len() > 0)
        .unwrap_or(false)
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl OfflineStore {
    pub fn load(dir: PathBuf) -> Self {
        Self {
            dir,
            index: Arc::new(OnceLock::new()),
            index_present: Arc::new(OnceLock::new()),
            mutation: Arc::new(Mutex::new(())),
            clearing: Arc::new(AtomicBool::new(false)),
        }
    }

    fn index(&self) -> &Mutex<Index> {
        self.index.get_or_init(|| Mutex::new(self.load_index()))
    }

    fn read_index(&self) -> Option<&Mutex<Index>> {
        if self.clearing.load(Ordering::Acquire) {
            return None;
        }
        if self.index.get().is_none()
            && !self
                .index_present
                .get_or_init(|| self.dir.is_dir())
        {
            return None;
        }
        Some(self.index())
    }

    fn load_index(&self) -> Index {
        let dir = &self.dir;
        // An unreadable or newer index cannot establish that audio is unreferenced.
        let (trusted, mut index) = match crate::fs_safe::load_json_strict_with(
            &dir.join("offline_index.json"),
            |bytes| {
                let index: Index = serde_json::from_slice(bytes).map_err(|err| err.to_string())?;
                if index.version != 1 {
                    return Err("Unsupported offline index version".into());
                }
                Ok(index)
            },
        ) {
            crate::fs_safe::LoadOutcome::Loaded(index) => (true, index),
            crate::fs_safe::LoadOutcome::Missing => (true, Index::default()),
            crate::fs_safe::LoadOutcome::Corrupt(_) => (
                false,
                Index {
                    version: 0,
                    entries: HashMap::new(),
                },
            ),
        };
        index.entries.retain(|key, entry| {
            entry.hash == stable_hash(key)
                && safe_ext(&entry.ext).is_some()
                && entry.file_name == format!("{}.{}", entry.hash, entry.ext)
                && !entry.playlists.is_empty()
        });
        let referenced: BTreeSet<_> = index
            .entries
            .values()
            .map(|entry| entry.file_name.as_str())
            .collect();
        if let Ok(files) = fs::read_dir(dir) {
            for file in files.flatten() {
                let path = file.path();
                if matches!(
                    path.extension().and_then(|ext| ext.to_str()),
                    Some("tmp" | "part")
                ) || (trusted && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| safe_ext(&ext.to_ascii_lowercase()).is_some())
                    && !referenced.contains(file.file_name().to_string_lossy().as_ref()))
                {
                    if path.is_dir() {
                        if file.file_name().to_string_lossy().ends_with(".ytdlp.part") {
                            let _ = fs::remove_dir_all(path);
                        }
                    } else {
                        let _ = fs::remove_file(path);
                    }
                }
            }
        }
        index
    }

    fn persist(&self, index: &Index) -> io::Result<()> {
        if index.version != 1 {
            return Err(io::Error::other("Unreadable offline index. Restore it or clear the offline cache first."));
        }
        crate::fs_safe::atomic_write_json(
            &self.dir.join("offline_index.json"),
            index,
            false,
            false,
        )?;
        crate::fs_safe::sync_dir(&self.dir)
    }

    pub fn lookup_local_path(&self, key: &str) -> Option<PathBuf> {
        let index = self
            .read_index()?
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let entry = index.entries.get(key.trim())?;
        entry.complete(&self.dir).then(|| self.dir.join(&entry.file_name))
    }

    fn pin_existing(&self, playlist_id: &str, key: &str) -> io::Result<bool> {
        let mut index = self
            .index()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if index.version != 1 {
            return Err(io::Error::other("Unreadable offline index. Restore it or clear the offline cache first."));
        }
        let Some(entry) = index.entries.get(key) else {
            return Ok(false);
        };
        if !entry.complete(&self.dir) {
            return Ok(false);
        }
        let mut next = index.clone();
        if next
            .entries
            .get_mut(key)
            .unwrap()
            .playlists
            .insert(playlist_id.into())
        {
            self.persist(&next)?;
            *index = next;
        }
        Ok(true)
    }

    fn install(&self, playlist_id: &str, key: &str, staged: &Path, ext: &str) -> io::Result<()> {
        if !valid_file(staged) || safe_ext(ext).is_none() {
            return Err(io::Error::other("Invalid offline audio file"));
        }
        let hash = stable_hash(key);
        let file_name = format!("{hash}.{ext}");
        let size_bytes = fs::metadata(staged)?.len();
        let mut index = self
            .index()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut next = index.clone();
        let mut playlists = next
            .entries
            .get(key)
            .map(|entry| entry.playlists.clone())
            .unwrap_or_default();
        playlists.insert(playlist_id.into());
        OpenOptions::new().write(true).open(staged)?.sync_all()?;
        fs::rename(staged, self.dir.join(&file_name))?;
        crate::fs_safe::sync_dir(&self.dir)?;
        next.entries.insert(
            key.into(),
            OfflineEntry {
                hash,
                file_name,
                ext: ext.into(),
                size_bytes,
                playlists,
            },
        );
        self.persist(&next)?;
        *index = next;
        Ok(())
    }

    pub fn remove_playlist(&mut self, playlist_id: &str) -> io::Result<()> {
        self.prune(playlist_id, None)
    }

    pub fn prune_playlist_track(&mut self, playlist_id: &str, key: &str) -> io::Result<()> {
        self.prune(playlist_id, Some(key))
    }

    fn prune(&self, playlist_id: &str, key: Option<&str>) -> io::Result<()> {
        let _mutation = self
            .mutation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut index = self
            .index()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut next = index.clone();
        let mut removed = Vec::new();
        next.entries.retain(|entry_key, entry| {
            if key.is_none_or(|key| key == entry_key) {
                entry.playlists.remove(playlist_id);
            }
            if entry.playlists.is_empty() {
                removed.push(entry.file_name.clone());
                false
            } else {
                true
            }
        });
        self.persist(&next)?;
        *index = next;
        for name in removed {
            remove_file(&self.dir.join(name))?;
        }
        crate::fs_safe::sync_dir(&self.dir)
    }

    pub fn clear_all(&mut self) -> io::Result<()> {
        let _mutation = self
            .mutation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut index = self
            .index()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.persist(&Index::default())?;
        *index = Index::default();
        for file in fs::read_dir(&self.dir)? {
            let path = file?.path();
            if path.is_file()
                && path
                    .file_name()
                    .is_some_and(|name| name != "offline_index.json")
            {
                remove_file(&path)?;
            }
        }
        crate::fs_safe::sync_dir(&self.dir)
    }

    pub fn clear_background(&self, on_done: impl FnOnce(io::Result<()>) + Send + 'static) {
        if self.clearing.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut store = self.clone();
        thread::spawn(move || {
            let result = store.clear_all();
            store.clearing.store(false, Ordering::Release);
            on_done(result);
        });
    }

    pub fn total_cache_bytes(&self) -> u64 {
        let Some(index) = self.read_index() else {
            return 0;
        };
        index
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .values()
            .filter(|entry| entry.complete(&self.dir))
            .fold(0u64, |total, entry| total.saturating_add(entry.size_bytes))
    }

    pub fn cached_track_count(&self) -> usize {
        let Some(index) = self.read_index() else {
            return 0;
        };
        index
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .values()
            .filter(|entry| entry.complete(&self.dir))
            .count()
    }

    pub fn playlist_stats(&self, playlist: &Playlist) -> PlaylistOfflineStats {
        let mut stats = PlaylistOfflineStats::default();
        for track in playlist
            .tracks
            .iter()
            .filter(|track| crate::cache::is_remote_stream_track(track))
        {
            stats.downloadable += 1;
            if self.lookup_local_path(track_key(track)).is_some() {
                stats.cached += 1;
                let index = self
                    .index()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if index
                    .entries
                    .get(track_key(track))
                    .is_some_and(|entry| entry.playlists.contains(&playlist.id))
                {
                    stats.pinned += 1;
                }
            }
        }
        stats.is_fully_offline = stats.downloadable > 0 && stats.pinned == stats.downloadable;
        stats.is_partially_offline = stats.pinned > 0 && !stats.is_fully_offline;
        stats
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB", "TiB"] {
        value /= 1024.0;
        unit = next;
        if value < 1024.0 {
            break;
        }
    }
    format!("{value:.1} {unit}")
}

fn safe_ext(ext: &str) -> Option<&str> {
    [
        "mp3", "m4a", "mp4", "opus", "ogg", "webm", "flac", "wav", "aac", "mkv", "mka",
    ]
    .contains(&ext)
    .then_some(ext)
}

#[derive(Clone, Default)]
pub struct DownloadProgress {
    pub active_playlist_id: String,
    pub completed: usize,
    pub total: usize,
    pub failed: usize,
    pub status_text: String,
    pub is_busy: bool,
}

#[derive(Default)]
pub struct OfflineDownloadManager {
    canceled: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    active_pid: Arc<Mutex<Option<u32>>>,
    progress: Arc<Mutex<DownloadProgress>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl OfflineDownloadManager {
    pub fn progress(&self) -> DownloadProgress {
        self.progress
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
        crate::child_guard::cancel_async(&self.active_pid);
    }

    #[cfg(test)]
    pub fn cancel_and_wait(&self) {
        self.cancel();
        if let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = worker.join();
        }
    }

    pub fn start(
        &self,
        store: OfflineStore,
        playlist: Playlist,
        on_progress: impl Fn() + Send + 'static,
    ) -> Result<(), String> {
        let generation = self.generation.clone();
        let active_pid = self.active_pid.clone();
        let expected = generation.load(Ordering::SeqCst);
        self.start_with(
            store,
            playlist,
            move |track, path, cancel| {
                fetch_track(track, path, cancel, &active_pid, &generation, expected)
            },
            on_progress,
        )
    }

    fn start_with<F, P>(
        &self,
        store: OfflineStore,
        playlist: Playlist,
        fetch: F,
        on_progress: P,
    ) -> Result<(), String>
    where
        F: Fn(&Track, &Path, &AtomicBool) -> Result<String, String> + Send + 'static,
        P: Fn() + Send + 'static,
    {
        let mut worker = self
            .worker
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if store.clearing.load(Ordering::Acquire)
            || worker.as_ref().is_some_and(|worker| !worker.is_finished())
        {
            return Err("An offline download is already running".into());
        }
        if let Some(previous) = worker.take() {
            let _ = previous.join();
        }
        fs::create_dir_all(&store.dir).map_err(|error| error.to_string())?;
        store.index();
        self.canceled.store(false, Ordering::SeqCst);
        let tracks: Vec<_> = playlist
            .tracks
            .into_iter()
            .filter(crate::cache::is_remote_stream_track)
            .collect();
        *self
            .progress
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = DownloadProgress {
            active_playlist_id: playlist.id.clone(),
            total: tracks.len(),
            is_busy: true,
            status_text: "Downloading...".into(),
            ..Default::default()
        };
        let progress = self.progress.clone();
        let canceled = self.canceled.clone();
        let result = thread::Builder::new()
            .name("offline-download".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                on_progress();
                for track in tracks {
                    if canceled.load(Ordering::SeqCst) {
                        break;
                    }
                    let key = track_key(&track);
                    let part =
                        store
                            .dir
                            .join(format!("{}.{}.part", stable_hash(key), std::process::id()));
                    let result = (|| {
                        let mutation = store
                            .mutation
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if canceled.load(Ordering::SeqCst) {
                            return Err("Download cancelled".into());
                        }
                        if store
                            .pin_existing(&playlist.id, key)
                            .map_err(|error| error.to_string())?
                        {
                            return Ok(());
                        }
                        drop(mutation);
                        let ext = fetch(&track, &part, &canceled)?;
                        let _mutation = store
                            .mutation
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if canceled.load(Ordering::SeqCst) {
                            return Err("Download cancelled".into());
                        }
                        store
                            .install(&playlist.id, key, &part, &ext)
                            .map_err(|error| error.to_string())
                    })();
                    let _ = fs::remove_file(&part);
                    if canceled.load(Ordering::SeqCst) {
                        break;
                    }
                    {
                        let mut state = progress.lock().unwrap_or_else(|error| error.into_inner());
                        state.completed += 1;
                        if result.is_err() {
                            state.failed += 1;
                        }
                        state.status_text = match result {
                            Err(error) => format!("Offline download failed: {error}"),
                            Ok(()) => format!("Downloading {}/{}...", state.completed, state.total),
                        };
                    }
                    on_progress();
                }
                {
                    let mut state = progress.lock().unwrap_or_else(|error| error.into_inner());
                    state.is_busy = false;
                    state.status_text = if canceled.load(Ordering::SeqCst) {
                        "Offline download cancelled".into()
                    } else {
                        format!("Offline download finished ({} failed)", state.failed)
                    };
                }
                on_progress();
                trim_allocator();
            });
        match result {
            Ok(handle) => {
                *worker = Some(handle);
                Ok(())
            }
            Err(error) => {
                self.progress
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .is_busy = false;
                Err(error.to_string())
            }
        }
    }
}

impl Drop for OfflineDownloadManager {
    fn drop(&mut self) {
        self.cancel();
        crate::child_guard::finish_cancellations();
    }
}

fn stream_http(
    stream: &ResolvedStream,
    part: &Path,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let ext = stream
        .container_fmt
        .as_deref()
        .and_then(safe_ext)
        .or_else(|| {
            stream
                .url
                .split('?')
                .next()?
                .rsplit('.')
                .next()
                .and_then(safe_ext)
        });
    let ext = ext.ok_or("Stream requires yt-dlp")?;
    if stream.is_live || stream.url.contains(".m3u8") || stream.url.contains(".mpd") {
        return Err("Stream requires yt-dlp".into());
    }
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(8))
        .timeout_read(Duration::from_secs(2))
        .timeout_write(Duration::from_secs(8))
        .build();
    let mut request = agent.get(&stream.url).set(
        "User-Agent",
        stream.user_agent.as_deref().unwrap_or("Mozilla/5.0"),
    );
    if let Some(referer) = &stream.referer {
        request = request.set("Referer", referer);
    }
    if cancel.load(Ordering::SeqCst) {
        return Err("Download cancelled".into());
    }
    let response = request.call().map_err(|error| error.to_string())?;
    if response.status() != 200 || response.header("Content-Range").is_some() {
        return Err("Incomplete audio response".into());
    }
    let content_type = response
        .header("Content-Type")
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("mpegurl")
        || content_type.contains("dash+xml")
        || content_type.contains("text/")
        || content_type.contains("json")
    {
        return Err("Not a direct audio stream".into());
    }
    let expected = response
        .header("Content-Length")
        .and_then(|value| value.parse::<u64>().ok());
    crate::fs_safe::download_to_file_verified(
        &mut response.into_reader(),
        part,
        expected,
        None,
        Some(cancel),
    )
    .map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof && error.to_string() == "Incomplete download" {
            "Incomplete audio download".into()
        } else {
            error.to_string()
        }
    })?;
    Ok(ext.into())
}

fn fetch_track(
    track: &Track,
    part: &Path,
    cancel: &AtomicBool,
    active_pid: &Arc<Mutex<Option<u32>>>,
    generation: &AtomicU64,
    expected: u64,
) -> Result<String, String> {
    let resolved = search::resolve_stream_with_generation(
        0, track_key(track), active_pid, Some((generation, expected)),
    );
    if let Ok(stream) = resolved {
        if let Ok(ext) = stream_http(&stream, part, cancel) {
            return Ok(ext);
        }
    }
    let _ = fs::remove_file(part);
    if cancel.load(Ordering::SeqCst) {
        return Err("Download cancelled".into());
    }
    fallback_download(track, part, cancel, active_pid)
}

fn fallback_download(
    track: &Track,
    part: &Path,
    cancel: &AtomicBool,
    active_pid: &Arc<Mutex<Option<u32>>>,
) -> Result<String, String> {
    fallback_download_with_command(track, part, cancel, active_pid, &mut Command::new("yt-dlp"))
}

fn fallback_download_with_command(
    track: &Track,
    part: &Path,
    cancel: &AtomicBool,
    active_pid: &Arc<Mutex<Option<u32>>>,
    command: &mut Command,
) -> Result<String, String> {
    let stage = part.with_extension("ytdlp.part");
    fs::create_dir(&stage).map_err(|error| error.to_string())?;
    let result = (|| {
        command
            .args([
                "--ignore-config",
                "--no-playlist",
                "--no-part",
                "--no-cache-dir",
                "--socket-timeout",
                "8",
                "--retries",
                "1",
                "-f",
                "bestaudio/best",
                "--paths",
            ])
            .arg(&stage)
            .args(["-o", "audio.%(ext)s", "--", track_key(track)])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = crate::child_guard::ChildGuard::spawn(
            command,
            Some(Arc::clone(active_pid)),
            Some(&|| cancel.load(Ordering::SeqCst)),
            crate::child_guard::StderrMode::Null,
        )
        .map_err(|error| {
            if cancel.load(Ordering::SeqCst) {
                "Download cancelled".into()
            } else {
                error.to_string()
            }
        })?;
        let mut terminated = false;
        let status = loop {
            if cancel.load(Ordering::SeqCst) && !terminated {
                crate::child_guard::cancel_async(active_pid);
                terminated = true;
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    break Ok(status);
                }
                Ok(None) => {
                    thread::sleep(Duration::from_millis(40));
                }
                Err(error) => {
                    break Err(error.to_string());
                }
            }
        };
        if cancel.load(Ordering::SeqCst) {
            return Err("Download cancelled".into());
        }
        if !status?.success() {
            return Err("yt-dlp download failed".into());
        }
        for file in fs::read_dir(&stage).map_err(|error| error.to_string())? {
            let path = file.map_err(|error| error.to_string())?.path();
            if let Some(ext) = path
                .extension()
                .and_then(|ext| ext.to_str())
                .and_then(safe_ext)
            {
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .and_then(|file| file.sync_all())
                    .map_err(|error| error.to_string())?;
                fs::rename(&path, part).map_err(|error| error.to_string())?;
                return Ok(ext.to_string());
            }
        }
        Err("yt-dlp produced no audio file".into())
    })();
    let _ = fs::remove_dir_all(stage);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "flyplayer-offline-{}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn store(&self) -> OfflineStore {
            OfflineStore::load(self.0.clone())
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn fallback_precancelled_download_cleans_stage_without_spawning() {
        let dir = TestDir::new();
        let part = dir.0.join("audio.part");
        let active_pid = Arc::new(Mutex::new(None));
        assert_eq!(
            fallback_download(&track("cancel"), &part, &AtomicBool::new(true), &active_pid),
            Err("Download cancelled".into())
        );
        assert_eq!(*active_pid.lock().unwrap(), None);
        assert!(!part.exists());
        assert!(!part.with_extension("ytdlp.part").exists());
    }

    #[cfg(unix)]
    #[test]
    fn fallback_cancellation_reaps_child_and_removes_staged_download() {
        let dir = TestDir::new();
        let part = dir.0.join("audio.part");
        let stage = part.with_extension("ytdlp.part");
        let cancel = AtomicBool::new(false);
        let active_pid = Arc::new(Mutex::new(None));
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "printf partial > \"$1/audio.mp3\"; exec sleep 30",
                "fake-yt-dlp",
            ])
            .arg(&stage);
        let (result, pid, staged) = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                fallback_download_with_command(
                    &track("cancel"),
                    &part,
                    &cancel,
                    &active_pid,
                    &mut command,
                )
            });
            let start = std::time::Instant::now();
            while !stage.join("audio.mp3").exists() && start.elapsed() < Duration::from_secs(3) {
                thread::sleep(Duration::from_millis(5));
            }
            let pid = *active_pid.lock().unwrap();
            let staged = stage.join("audio.mp3").exists();
            cancel.store(true, Ordering::SeqCst);
            (worker.join().unwrap(), pid, staged)
        });
        assert!(staged, "fake yt-dlp must start writing before cancellation");
        let pid = pid.expect("running download must publish its PID");
        assert_eq!(result, Err("Download cancelled".into()));
        assert_eq!(*active_pid.lock().unwrap(), None);
        assert!(!part.exists());
        assert!(!stage.exists());
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[cfg(unix)]
    #[test]
    fn fallback_failed_download_preserves_error_and_cleans_stage() {
        let dir = TestDir::new();
        let part = dir.0.join("audio.part");
        let active_pid = Arc::new(Mutex::new(None));
        let mut command = Command::new("sh");
        command.args(["-c", "exit 1"]);
        assert_eq!(
            fallback_download_with_command(
                &track("failed"),
                &part,
                &AtomicBool::new(false),
                &active_pid,
                &mut command,
            ),
            Err("yt-dlp download failed".into())
        );
        assert_eq!(*active_pid.lock().unwrap(), None);
        assert!(!part.exists());
        assert!(!part.with_extension("ytdlp.part").exists());
    }

    fn track(name: &str) -> Track {
        Track {
            id: name.into(),
            url: format!("https://example.test/{name}"),
            source: "youtube".into(),
            ..Default::default()
        }
    }

    fn playlist(id: &str, tracks: Vec<Track>) -> Playlist {
        Playlist {
            id: id.into(),
            name: id.into(),
            tracks,
        }
    }

    fn install(store: &OfflineStore, playlist: &str, track: &Track) -> PathBuf {
        store.index();
        let part = store.dir.join("test.part");
        fs::write(&part, b"audio").unwrap();
        store
            .install(playlist, track_key(track), &part, "mp3")
            .unwrap();
        store.lookup_local_path(track_key(track)).unwrap()
    }

    fn wait(manager: &OfflineDownloadManager) {
        manager
            .worker
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn deterministic_identity_and_size_formatting() {
        assert_eq!(stable_hash(""), "cbf29ce484222325_0");
        assert_eq!(stable_hash("hello"), "a430d84680aabd0b_5");
        assert_eq!(stable_hash("\u{e9}").rsplit('_').next(), Some("2"));
        let mut value = track("one");
        value.url = "  https://example.test/one  ".into();
        assert_eq!(track_key(&value), "https://example.test/one");
        value.url = " ".into();
        value.id = " id ".into();
        assert_eq!(track_key(&value), "id");
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MiB");
    }

    #[test]
    fn unused_store_is_lazy_and_first_use_reconciles_orphan_audio() {
        let dir = TestDir::new();
        fs::write(dir.0.join("orphan.mp3"), b"audio").unwrap();
        fs::write(dir.0.join("stale.part"), b"partial").unwrap();
        let store = dir.store();
        assert!(store.index.get().is_none());
        assert_eq!(store.cached_track_count(), 0);
        assert_eq!(store.total_cache_bytes(), 0);
        assert!(store.lookup_local_path("missing").is_none());
        assert!(store.index.get().is_some());
        assert!(!dir.0.join("orphan.mp3").exists());
        assert!(!dir.0.join("stale.part").exists());
    }

    #[test]
    fn reconciliation_only_removes_orphans_with_a_trusted_index() {
        let dir = TestDir::new();
        let store = dir.store();
        let value = track("one");
        let committed = install(&store, "A", &value);
        let orphan = dir.0.join("uncommitted.opus");
        fs::write(&orphan, b"audio").unwrap();
        fs::write(dir.0.join("notes.txt"), b"keep").unwrap();
        assert_eq!(dir.store().cached_track_count(), 1);
        assert!(committed.exists());
        assert!(!orphan.exists());
        fs::write(dir.0.join("offline_index.json"), b"{").unwrap();
        assert_eq!(dir.store().cached_track_count(), 0);
        assert!(committed.exists());
        assert!(dir.store().remove_playlist("A").is_err());
        assert_eq!(fs::read(dir.0.join("offline_index.json")).unwrap(), b"{");
        assert!(dir.0.join("notes.txt").exists());
    }

    #[test]
    fn playlist_stats_separate_global_cache_and_ownership() {
        let dir = TestDir::new();
        let store = dir.store();
        let value = track("shared");
        install(&store, "A", &value);
        let other = playlist("B", vec![value.clone()]);
        assert_eq!(store.playlist_stats(&other).cached, 1);
        assert_eq!(store.playlist_stats(&other).pinned, 0);
        assert!(!store.playlist_stats(&other).is_fully_offline);
        assert_eq!(
            store
                .playlist_stats(&playlist("A", vec![value.clone()]))
                .pinned,
            1
        );
        store.pin_existing("B", track_key(&value)).unwrap();
        assert_eq!(store.playlist_stats(&other).pinned, 1);
    }

    #[test]
    fn cancel_and_background_clear_do_not_wait_for_blocked_fetch_or_allow_stale_install() {
        let dir = TestDir::new();
        let store = dir.store();
        let manager = OfflineDownloadManager::default();
        let (started, ready) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        manager
            .start_with(
                store.clone(),
                playlist("A", vec![track("one")]),
                move |_, part, _| {
                    started.send(()).unwrap();
                    blocked.recv().unwrap();
                    fs::write(part, b"late audio").unwrap();
                    Ok("mp3".into())
                },
                || {},
            )
            .unwrap();
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        let start = std::time::Instant::now();
        manager.cancel();
        assert!(start.elapsed() < Duration::from_millis(100));
        let (cleared, done) = mpsc::channel();
        store.clear_background(move |result| {
            cleared.send(result).unwrap();
        });
        done.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
        release.send(()).unwrap();
        wait(&manager);
        assert_eq!(store.cached_track_count(), 0);
        assert!(store.lookup_local_path(track_key(&track("one"))).is_none());
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        manager
            .start_with(
                store.clone(),
                playlist("B", vec![track("two")]),
                |_, part, _| {
                    fs::write(part, b"new audio").unwrap();
                    Ok("mp3".into())
                },
                || {},
            )
            .unwrap();
        wait(&manager);
        assert_eq!(
            store
                .playlist_stats(&playlist("B", vec![track("two")]))
                .pinned,
            1
        );
    }

    #[test]
    fn dropping_manager_never_joins_a_blocked_worker() {
        let dir = TestDir::new();
        let manager = OfflineDownloadManager::default();
        let (started, ready) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let signaled = Arc::new(AtomicBool::new(false));
        let progress_signaled = signaled.clone();
        manager
            .start_with(
                dir.store(),
                playlist("A", vec![track("one")]),
                move |_, _, cancel| {
                    started.send(()).unwrap();
                    blocked.recv().unwrap();
                    assert!(cancel.load(Ordering::SeqCst));
                    Err("cancelled".into())
                },
                move || {
                    if progress_signaled.swap(true, Ordering::SeqCst) {
                        finished.send(()).unwrap();
                    }
                },
            )
            .unwrap();
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        let start = std::time::Instant::now();
        drop(manager);
        assert!(start.elapsed() < Duration::from_millis(100));
        release.send(()).unwrap();
        done.recv_timeout(Duration::from_secs(3)).unwrap();
    }

    #[test]
    fn shared_track_is_deleted_only_after_last_playlist() {
        let dir = TestDir::new();
        let mut store = dir.store();
        let shared = track("shared");
        let path = install(&store, "A", &shared);
        assert!(store.pin_existing("B", track_key(&shared)).unwrap());
        assert!(store.pin_existing("B", track_key(&shared)).unwrap());
        assert_eq!(store.cached_track_count(), 1);
        assert_eq!(store.total_cache_bytes(), 5);
        store.remove_playlist("A").unwrap();
        assert!(path.exists());
        assert_eq!(dir.store().cached_track_count(), 1);
        store.remove_playlist("B").unwrap();
        assert!(!path.exists());
        assert_eq!(dir.store().cached_track_count(), 0);
    }

    #[test]
    fn prune_track_preserves_shared_file_and_other_tracks() {
        let dir = TestDir::new();
        let mut store = dir.store();
        let shared = track("shared");
        let other = track("other");
        let shared_path = install(&store, "A", &shared);
        let other_path = install(&store, "A", &other);
        store.pin_existing("B", track_key(&shared)).unwrap();
        store.prune_playlist_track("A", track_key(&shared)).unwrap();
        assert!(shared_path.exists());
        assert!(other_path.exists());
        store.prune_playlist_track("B", track_key(&shared)).unwrap();
        assert!(!shared_path.exists());
        assert!(other_path.exists());
    }

    #[test]
    fn atomic_index_recovery_and_stale_cleanup() {
        let dir = TestDir::new();
        let store = dir.store();
        let value = track("one");
        install(&store, "A", &value);
        store.pin_existing("B", track_key(&value)).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.0.join("offline_index.json")).unwrap()).unwrap();
        assert_eq!(json["version"], 1);
        assert_eq!(
            json["entries"][track_key(&value)]["playlists"],
            serde_json::json!(["A", "B"])
        );
        assert!(dir.store().lookup_local_path(track_key(&value)).is_some());
        fs::write(dir.0.join("offline_index.999.0.tmp"), b"partial").unwrap();
        fs::write(dir.0.join("audio.part"), b"partial").unwrap();
        fs::create_dir(dir.0.join("audio.ytdlp.part")).unwrap();
        fs::write(dir.0.join("audio.ytdlp.part/payload"), b"partial").unwrap();
        for corrupt in [
            "{",
            "not json",
            "{\"version\":1,\"entries\":",
            "{\"version\":2,\"entries\":{}}",
        ] {
            fs::write(dir.0.join("offline_index.json"), corrupt).unwrap();
            let recovered = dir.store();
            assert_eq!(recovered.cached_track_count(), 0);
            assert_eq!(recovered.total_cache_bytes(), 0);
        }
        assert!(!dir.0.join("offline_index.999.0.tmp").exists());
        assert!(!dir.0.join("audio.part").exists());
        assert!(!dir.0.join("audio.ytdlp.part").exists());
        let mut recovered = dir.store();
        recovered.clear_all().unwrap();
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        assert_eq!(dir.store().cached_track_count(), 0);
    }

    #[test]
    fn lookup_handles_missing_empty_and_externally_deleted_files() {
        let dir = TestDir::new();
        let store = dir.store();
        let value = track("one");
        assert!(store.lookup_local_path(track_key(&value)).is_none());
        let path = install(&store, "A", &value);
        assert_eq!(
            store.lookup_local_path(track_key(&value)),
            Some(path.clone())
        );
        fs::write(&path, b"a").unwrap();
        assert_eq!(dir.store().cached_track_count(), 0);
        assert!(!store.pin_existing("B", track_key(&value)).unwrap());
        assert_eq!(store.total_cache_bytes(), 0);
        fs::write(&path, b"").unwrap();
        assert!(store.lookup_local_path(track_key(&value)).is_none());
        fs::remove_file(&path).unwrap();
        assert!(store.lookup_local_path(track_key(&value)).is_none());
        assert_eq!(store.cached_track_count(), 0);
    }

    #[test]
    fn failed_atomic_write_keeps_previous_index_and_cleans_temp() {
        let dir = TestDir::new();
        let store = dir.store();
        let value = track("one");
        let audio = install(&store, "A", &value);
        let path = dir.0.join("offline_index.json");
        let backup = dir.0.join("index.backup");
        fs::rename(&path, &backup).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(store.pin_existing("B", track_key(&value)).is_err());
        assert_eq!(
            store.index().lock().unwrap().entries[track_key(&value)]
                .playlists
                .len(),
            1
        );
        assert!(audio.exists());
        assert!(!fs::read_dir(&dir.0).unwrap().any(|file| file
            .unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "tmp")));
        fs::remove_dir(&path).unwrap();
        fs::rename(&backup, &path).unwrap();
        assert_eq!(dir.store().cached_track_count(), 1);
    }

    #[test]
    fn direct_stream_uses_resolved_headers_and_bounded_worker() {
        let dir = TestDir::new();
        let store = dir.store();
        let manager = OfflineDownloadManager::default();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/audio.mp3", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                assert!(request.len() < 8192);
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
            assert!(request.contains("user-agent: offline-test"));
            assert!(request.contains("referer: https://example.test/"));
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n").unwrap();
            for _ in 0..4 {
                socket.write_all(&[42u8; 16 * 1024]).unwrap();
            }
        });
        let stream = ResolvedStream {
            url,
            user_agent: Some("offline-test".into()),
            referer: Some("https://example.test/".into()),
            container_fmt: Some("mp3".into()),
            ..Default::default()
        };
        manager
            .start_with(
                store.clone(),
                playlist("A", vec![track("one")]),
                move |_, path, cancel| stream_http(&stream, path, cancel),
                || {},
            )
            .unwrap();
        wait(&manager);
        server.join().unwrap();
        assert_eq!(manager.progress().failed, 0);
        assert_eq!(store.total_cache_bytes(), 65536);
        assert_eq!(store.cached_track_count(), 1);
    }

    #[test]
    fn partial_http_response_cannot_be_published_as_complete_audio() {
        let dir = TestDir::new();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/audio.mp3", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).unwrap() > 0);
            socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-2/9\r\nContent-Length: 3\r\n\r\nabc").unwrap();
        });
        let part = dir.0.join("audio.part");
        let stream = ResolvedStream { url, ..Default::default() };
        assert!(stream_http(&stream, &part, &AtomicBool::new(false)).is_err());
        assert!(!part.exists());
        server.join().unwrap();
    }

    #[test]
    fn sleeping_track_rechecks_download_and_clear_at_wake() {
        let dir = TestDir::new();
        let mut store = dir.store();
        let value = track("wake");
        let mut engine = crate::audio_engine::AudioEngine::new(|| {}).unwrap();
        engine.current_url = value.url.clone();
        engine.remember_offline_source(&store, &value.url);
        engine.position = 42.125;
        assert!(engine.enter_light_sleep());
        let path = install(&store, "A", &value);
        assert_eq!(engine.wake_url(), path.to_string_lossy());
        store.clear_all().unwrap();
        assert_eq!(engine.wake_url(), value.url);
        assert_eq!(engine.position, 42.125);
    }

    #[test]
    fn direct_stream_rejects_hls_and_canceled_requests_before_io() {
        let dir = TestDir::new();
        let part = dir.0.join("audio.part");
        let mut stream = ResolvedStream {
            url: "https://example.invalid/list.m3u8".into(),
            container_fmt: Some("mp3".into()),
            ..Default::default()
        };
        assert!(stream_http(&stream, &part, &AtomicBool::new(false)).is_err());
        stream.url = "https://example.invalid/audio.mp3".into();
        assert!(stream_http(&stream, &part, &AtomicBool::new(true)).is_err());
        assert!(!part.exists());
    }

    #[test]
    fn playlist_stats_ignore_local_tracks() {
        let dir = TestDir::new();
        let store = dir.store();
        let first = track("one");
        let second = track("two");
        let local = Track {
            source: "local".into(),
            url: "/music/song.mp3".into(),
            ..Default::default()
        };
        let playlist = playlist("A", vec![first.clone(), second.clone(), local]);
        let empty = store.playlist_stats(&playlist);
        assert_eq!(empty.downloadable, 2);
        assert!(!empty.is_fully_offline && !empty.is_partially_offline);
        install(&store, "A", &first);
        assert!(store.playlist_stats(&playlist).is_partially_offline);
        install(&store, "A", &second);
        assert!(store.playlist_stats(&playlist).is_fully_offline);
    }

    #[test]
    fn sequential_worker_deduplicates_and_clear_removes_all_audio() {
        let dir = TestDir::new();
        let mut store = dir.store();
        let manager = OfflineDownloadManager::default();
        assert!(manager.worker.lock().unwrap().is_none());
        let first = track("one");
        let second = track("two");
        install(&store, "A", &first);
        let calls = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let in_flight = active.clone();
        manager
            .start_with(
                store.clone(),
                playlist(
                    "B",
                    vec![
                        first.clone(),
                        second.clone(),
                        second.clone(),
                        Track {
                            source: "local".into(),
                            url: "/song.mp3".into(),
                            ..Default::default()
                        },
                    ],
                ),
                move |_, path, _| {
                    assert_eq!(in_flight.fetch_add(1, Ordering::SeqCst), 0);
                    seen.fetch_add(1, Ordering::SeqCst);
                    fs::write(path, b"download").unwrap();
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    Ok("mp3".into())
                },
                || {},
            )
            .unwrap();
        wait(&manager);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let progress = manager.progress();
        assert_eq!(progress.total, 3);
        assert_eq!(progress.completed, 3);
        assert_eq!(progress.failed, 0);
        assert!(!progress.is_busy);
        assert_eq!(store.cached_track_count(), 2);
        assert_eq!(store.total_cache_bytes(), 13);
        store.remove_playlist("A").unwrap();
        assert!(store.lookup_local_path(track_key(&first)).is_some());
        store.clear_all().unwrap();
        assert_eq!(store.total_cache_bytes(), 0);
        assert_eq!(store.cached_track_count(), 0);
        assert!(store.lookup_local_path(track_key(&first)).is_none());
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        assert_eq!(dir.store().cached_track_count(), 0);
    }

    #[test]
    fn cancellation_cleans_partial_and_rejects_parallel_worker() {
        let dir = TestDir::new();
        let store = dir.store();
        let manager = OfflineDownloadManager::default();
        let (started, ready) = mpsc::channel();
        manager
            .start_with(
                store.clone(),
                playlist("A", vec![track("one"), track("two")]),
                move |_, part, cancel| {
                    fs::write(part, b"partial").unwrap();
                    started.send(part.to_path_buf()).unwrap();
                    while !cancel.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err("Download cancelled".into())
                },
                || {},
            )
            .unwrap();
        let part = ready.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(part.exists());
        assert!(manager
            .start_with(
                store.clone(),
                playlist("B", vec![]),
                |_, _, _| unreachable!(),
                || {}
            )
            .is_err());
        manager.cancel_and_wait();
        assert!(!part.exists());
        assert!(!manager.progress().is_busy);
        assert_eq!(store.cached_track_count(), 0);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    #[test]
    fn failed_fetch_cleans_partial_and_continues_sequentially() {
        let dir = TestDir::new();
        let store = dir.store();
        let manager = OfflineDownloadManager::default();
        manager
            .start_with(
                store.clone(),
                playlist("A", vec![track("bad"), track("good")]),
                |track, part, _| {
                    fs::write(part, b"audio").unwrap();
                    if track.id == "bad" {
                        Err("Injected fetch failure".into())
                    } else {
                        Ok("mp3".into())
                    }
                },
                || {},
            )
            .unwrap();
        wait(&manager);
        assert_eq!(manager.progress().completed, 2);
        assert_eq!(manager.progress().failed, 1);
        assert_eq!(store.cached_track_count(), 1);
        assert!(!fs::read_dir(&dir.0).unwrap().any(|file| file
            .unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "part")));
    }
}
