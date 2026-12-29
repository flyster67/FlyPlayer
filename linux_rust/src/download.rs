//! Single-slot background "Save to Local" downloader using yt-dlp + optional ffmpeg.
//! Uses atomic staging inside the target directory (zero `/tmp` copies) and drops all
//! buffers immediately on completion for zero passive RAM overhead.

use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::audio_ffmpeg::read_capped_and_drain;
use crate::local::{move_unique, sanitize_track_title, track_from_local_path, StagingDir};
use crate::types::{hide_window, trim_allocator, Track};

const STDERR_CAP: usize = 16 * 1024;
const AUDIO_EXTS: &[&str] = &[
    "mp3", "m4a", "mp4", "opus", "ogg", "webm", "flac", "wav", "aac", "mkv", "mka",
];

pub struct SaveToLocalManager {
    busy: Arc<AtomicBool>,
    canceled: Arc<AtomicBool>,
    active_pid: Arc<Mutex<Option<u32>>>,
}

impl Default for SaveToLocalManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SaveToLocalManager {
    pub fn new() -> Self {
        Self {
            busy: Arc::new(AtomicBool::new(false)),
            canceled: Arc::new(AtomicBool::new(false)),
            active_pid: Arc::new(Mutex::new(None)),
        }
    }

    #[allow(dead_code)]
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.active_pid.lock() {
            if let Some(pid) = *guard {
                kill_pid(pid);
            }
        }
    }

    pub fn start<S, D>(
        &self,
        track: Track,
        target_dir: PathBuf,
        on_status: S,
        on_done: D,
    ) -> Result<(), String>
    where
        S: Fn(String) + Send + Sync + 'static,
        D: FnOnce(Result<Track, String>) + Send + 'static,
    {
        if track.url.trim().is_empty()
            || (!track.url.starts_with("http://") && !track.url.starts_with("https://"))
        {
            return Err("Only online streams can be saved to Local".to_string());
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("A download is already in progress".to_string());
        }

        self.canceled.store(false, Ordering::SeqCst);
        let busy = Arc::clone(&self.busy);
        let canceled = Arc::clone(&self.canceled);
        let active_pid = Arc::clone(&self.active_pid);

        thread::Builder::new()
            .name("save-local".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let result = run_download(&track, &target_dir, &canceled, &active_pid, &on_status);
                if let Ok(mut guard) = active_pid.lock() {
                    *guard = None;
                }
                busy.store(false, Ordering::SeqCst);
                on_done(result);
                trim_allocator();
            })
            .map_err(|e| {
                self.busy.store(false, Ordering::SeqCst);
                format!("Failed to start download thread: {e}")
            })?;

        Ok(())
    }
}

impl Drop for SaveToLocalManager {
    fn drop(&mut self) {
        self.cancel();
        finish_cancellations();
    }
}

fn has_ffmpeg() -> bool {
    let mut cmd = Command::new("ffmpeg");
    hide_window(&mut cmd);
    cmd.arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn build_stem(track: &Track) -> String {
    let raw = if !track.artist.trim().is_empty()
        && !track.artist.eq_ignore_ascii_case("Unknown Artist")
        && !track.title.contains(" - ")
    {
        format!("{} - {}", track.artist.trim(), track.title.trim())
    } else {
        track.title.clone()
    };
    sanitize_track_title(&raw)
}

fn run_download(
    track: &Track,
    target_dir: &Path,
    canceled: &Arc<AtomicBool>,
    active_pid: &Arc<Mutex<Option<u32>>>,
    on_status: &(dyn Fn(String) + Send + Sync),
) -> Result<Track, String> {
    let job = StagingDir::reserve(target_dir, "download")
        .map_err(|e| format!("Failed to create staging dir: {e}"))?;
    let staging = &job.0;

    if canceled.load(Ordering::SeqCst) {
        return Err("Download cancelled".to_string());
    }

    let ffmpeg_ok = has_ffmpeg();
    let temp_arg = format!("temp:{}", staging.display());
    let home_arg = format!("home:{}", staging.display());
    let mut cmd = Command::new("yt-dlp");
    hide_window(&mut cmd);
    cmd.args([
        "--ignore-config",
        "--no-playlist",
        "--no-part",
        "--newline",
        "--embed-metadata",
        "--paths",
        &home_arg,
        "--paths",
        &temp_arg,
        "-o",
        "download.%(ext)s",
    ]);
    if ffmpeg_ok {
        cmd.args(["-x", "--audio-format", "mp3", "--audio-quality", "2"]);
    } else {
        cmd.args([
            "-f",
            "bestaudio[ext=m4a]/bestaudio[ext=mp3]/bestaudio[ext=opus]/bestaudio",
        ]);
    }
    cmd.arg(track.url.trim())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let (status, stderr_bytes) = run_cancellable_command(&mut cmd, canceled, active_pid, |line| {
        if let Some(pct) = parse_progress_line(line) {
            on_status(format!("Saving: {pct}"));
        }
    })?;

    if canceled.load(Ordering::SeqCst) {
        return Err("Download cancelled".to_string());
    }
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let msg = stderr.trim();
        return Err(if msg.is_empty() {
            format!("yt-dlp exited with {status}")
        } else {
            msg.lines().last().unwrap_or(msg).to_string()
        });
    }

    let staged_file = find_staged_audio(staging)
        .ok_or_else(|| "Download completed without an audio file".to_string())?;
    let ext = staged_file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp3");
    let stem = build_stem(track);
    let final_path = move_unique(&staged_file, target_dir, &stem, ext)
        .map_err(|e| format!("Failed to move downloaded file: {e}"))?;

    Ok(track_from_local_path(&final_path))
}

struct ChildGuard {
    child: Child,
    active_pid: Arc<Mutex<Option<u32>>>,
}

impl ChildGuard {
    fn wait(&mut self) -> io::Result<ExitStatus> {
        loop {
            let mut active = self
                .active_pid
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if let Some(status) = self.child.try_wait()? {
                if *active == Some(self.child.id()) {
                    *active = None;
                }
                return Ok(status);
            }
            drop(active);
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let mut active = self
            .active_pid
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if self.child.try_wait().ok().flatten().is_none() {
            kill_pid(self.child.id());
        }
        if *active == Some(self.child.id()) {
            *active = None;
        }
        let _ = self.child.wait();
    }
}

fn run_cancellable_command(
    cmd: &mut Command,
    canceled: &AtomicBool,
    active_pid: &Arc<Mutex<Option<u32>>>,
    mut on_line: impl FnMut(&str),
) -> Result<(ExitStatus, Vec<u8>), String> {
    let mut guard = active_pid.lock().unwrap_or_else(|err| err.into_inner());
    if canceled.load(Ordering::SeqCst) {
        return Err("Download cancelled".to_string());
    }
    own_process_group(cmd);
    let child = cmd
        .spawn()
        .map_err(|e| format!("yt-dlp unavailable: {e}"))?;
    *guard = Some(child.id());
    drop(guard);

    let mut child = ChildGuard {
        child,
        active_pid: Arc::clone(active_pid),
    };
    let stdout = child.child.stdout.take();
    let stderr = child.child.stderr.take();

    thread::scope(|scope| {
        let stderr_handle = thread::Builder::new()
            .name("save-local-stderr".into())
            .stack_size(128 * 1024)
            .spawn_scoped(scope, move || match stderr {
                Some(pipe) => read_capped_and_drain(pipe, STDERR_CAP).unwrap_or_default(),
                None => Vec::new(),
            })
            .map_err(|e| format!("Failed to start stderr reader: {e}"))?;

        if let Some(stdout) = stdout {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if canceled.load(Ordering::SeqCst) {
                    break;
                }
                on_line(&line);
            }
        }
        if canceled.load(Ordering::SeqCst) {
            if let Ok(guard) = active_pid.lock() {
                if let Some(pid) = *guard {
                    kill_pid(pid);
                }
            }
        }
        let status = child
            .wait()
            .map_err(|e| format!("yt-dlp wait failed: {e}"))?;
        drop(child);
        let stderr_bytes = stderr_handle.join().unwrap_or_default();
        Ok((status, stderr_bytes))
    })
}

fn find_staged_audio(staging: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(staging).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| AUDIO_EXTS.iter().any(|a| ext.eq_ignore_ascii_case(a)))
        {
            return Some(path);
        }
    }
    None
}

fn parse_progress_line(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if !trimmed.starts_with("[download]") {
        return None;
    }
    trimmed.split_whitespace().find(|tok| tok.ends_with('%'))
}

#[cfg(unix)]
static TERMINATING_GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub(crate) fn finish_cancellations() {
    #[cfg(unix)]
    {
        let mut groups = TERMINATING_GROUPS
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for pid in groups.drain(..) {
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
}

#[cfg(unix)]
pub(crate) fn kill_pid(pid: u32) {
    let mut groups = TERMINATING_GROUPS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if groups.contains(&pid) {
        return;
    }
    unsafe {
        if libc::kill(-(pid as libc::pid_t), libc::SIGTERM) == -1 {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
            return;
        }
    }
    groups.push(pid);
    drop(groups);
    if thread::Builder::new()
        .name("child-kill".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            thread::sleep(Duration::from_millis(300));
            let mut groups = TERMINATING_GROUPS
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(position) = groups.iter().position(|group| *group == pid) {
                unsafe {
                    libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                }
                groups.swap_remove(position);
            }
        })
        .is_err()
    {
        finish_cancellations();
    }
}

pub(crate) fn own_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    #[cfg(not(unix))]
    let _ = command;
}

#[cfg(windows)]
pub(crate) fn kill_pid(pid: u32) {
    let mut cmd = Command::new("taskkill");
    hide_window(&mut cmd);
    let _ = cmd
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("flyplayer-dl-{name}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn build_stem_combines_artist_and_title_safely() {
        let t = Track {
            title: "Song/Name".into(),
            artist: "Artist".into(),
            ..Track::default()
        };
        assert_eq!(build_stem(&t), "Artist - SongName");

        let t2 = Track {
            title: "Artist - Song".into(),
            artist: "Artist".into(),
            ..Track::default()
        };
        assert_eq!(build_stem(&t2), "Artist - Song");
        assert_eq!(
            build_stem(&Track {
                title: "nul. ..".into(),
                ..Track::default()
            }),
            "_nul"
        );
        assert_eq!(
            build_stem(&Track {
                title: "演奏?*".into(),
                artist: "שיר:".into(),
                ..Track::default()
            }),
            "שיר - 演奏"
        );
    }

    #[test]
    fn parse_progress_extracts_percentage() {
        assert_eq!(
            parse_progress_line("[download]  42.3% of ~3.50MiB at 1.20MiB/s"),
            Some("42.3%")
        );
        assert_eq!(
            parse_progress_line("[ExtractAudio] Destination: a.mp3"),
            None
        );
    }

    #[test]
    fn rejects_non_http_and_cleans_staging() {
        let dir = temp_dir("staging");
        let job = StagingDir::reserve(&dir, "download").unwrap();
        let staging = job.0.clone();
        drop(job);
        assert!(!staging.exists());

        let mgr = SaveToLocalManager::new();
        let err = mgr
            .start(
                Track {
                    url: "/local/song.mp3".into(),
                    ..Track::default()
                },
                dir.clone(),
                |_| {},
                |_| {},
            )
            .unwrap_err();
        assert!(err.contains("online streams"));
        assert!(!mgr.is_busy());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn find_staged_audio_ignores_non_audio_files() {
        let dir = temp_dir("audio-filter");
        fs::write(dir.join("cover.jpg"), b"img").unwrap();
        fs::write(dir.join("temp.part"), b"part").unwrap();
        assert!(find_staged_audio(&dir).is_none());
        let audio = dir.join("download.MP3");
        fs::write(&audio, b"mp3").unwrap();
        assert_eq!(find_staged_audio(&dir), Some(audio));
        fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn cancellable_command_drains_large_stderr_and_respects_pre_cancel() {
        let active_pid = Arc::new(Mutex::new(None));
        let canceled = AtomicBool::new(true);
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo should-not-run"]);
        let err = run_cancellable_command(&mut cmd, &canceled, &active_pid, |_| {}).unwrap_err();
        assert!(err.contains("cancelled"));
        assert!(active_pid.lock().unwrap().is_none());

        canceled.store(false, Ordering::SeqCst);
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "head -c 131072 /dev/zero | tr '\\0' e >&2; echo '[download]  50.0% of 1MiB'",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut lines = Vec::new();
        let (status, stderr) = run_cancellable_command(&mut cmd, &canceled, &active_pid, |line| {
            lines.push(line.to_string());
        })
        .unwrap();
        assert!(status.success());
        assert_eq!(stderr.len(), STDERR_CAP);
        assert_eq!(lines, vec!["[download]  50.0% of 1MiB"]);
        assert!(active_pid.lock().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_terminates_helpers_even_when_sigterm_is_ignored() {
        use std::io::Read;
        use std::sync::mpsc;
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "trap '' TERM; sh -c 'trap \"\" TERM; echo ready; sleep 30' & wait",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        own_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        assert_eq!(
            unsafe { libc::getpgid(child.id() as libc::pid_t) },
            child.id() as libc::pid_t
        );
        let (send, receive) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut remaining = Vec::new();
            output.read_to_end(&mut remaining).unwrap();
            send.send(()).unwrap();
        });
        let start = std::time::Instant::now();
        kill_pid(child.id());
        assert!(start.elapsed() < Duration::from_millis(100));
        let result = receive.recv_timeout(Duration::from_secs(3));
        unsafe {
            libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
        }
        assert!(result.is_ok(), "helper still holds output pipe open");
        assert!(!child.wait().unwrap().success());
        reader.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_finishes_pending_escalation_without_waiting() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "trap '' TERM; echo ready; while :; do sleep 30; done"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        own_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "ready");
        kill_pid(child.id());
        let start = std::time::Instant::now();
        finish_cancellations();
        assert!(start.elapsed() < Duration::from_millis(100));
        assert!(!child.wait().unwrap().success());
    }
}
