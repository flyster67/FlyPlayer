use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use crate::audio_ffmpeg::read_capped_and_drain;
use crate::types::{hide_window, trim_allocator, Track};

const STDERR_CAP: usize = 4096;

/// Single-slot background MP3 extractor.
pub struct Mp4Extractor {
    busy: Arc<AtomicBool>,
}

impl Mp4Extractor {
    pub fn new() -> Self {
        Self {
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    #[allow(dead_code)]
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    pub fn start<F>(&self, input_path: PathBuf, on_done: F) -> Result<(), String>
    where
        F: FnOnce(Result<Track, String>) + Send + 'static,
    {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err("MP3 extraction already in progress".into());
        }
        let guard = BusyGuard(Arc::clone(&self.busy));

        std::thread::Builder::new()
            .name("mp4-extract".into())
            .spawn(move || {
                let _guard = guard;
                let result = extract_mp3(&input_path)
                    .map(|final_path| crate::local::track_from_local_path(&final_path));
                on_done(result);
                trim_allocator();
            })
            .map_err(|err| format!("failed to start MP3 extraction thread: {err}"))?;

        Ok(())
    }
}

struct BusyGuard(Arc<AtomicBool>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn reserve_part(dir: &Path) -> Result<PathBuf, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let path = dir.join(format!(
            ".flyplayer-mp3-{}-{}.part",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match File::create_new(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Cannot reserve MP3 output: {e}")),
        }
    }
}

fn extract_mp3(input: &Path) -> Result<PathBuf, String> {
    extract_mp3_with_bin("ffmpeg", input)
}

/// Extracts an MP3 next to `input` using `ffmpeg_bin`, exposing the final path.
pub fn extract_mp3_with_bin(ffmpeg_bin: &str, input: &Path) -> Result<PathBuf, String> {
    let dir = input.parent().ok_or("input path has no parent directory")?;
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("input path has no file stem")?;
    let part_path = reserve_part(dir)?;

    let mut command = Command::new(ffmpeg_bin);
    hide_window(&mut command);
    let mut child = match command
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(input)
        .args(["-vn", "-sn", "-dn", "-c:a", "libmp3lame", "-q:a", "2"])
        .args(["-f", "mp3"])
        .arg(&part_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            let _ = fs::remove_file(&part_path);
            let message = if err.kind() == std::io::ErrorKind::NotFound {
                format!("ffmpeg not found ('{ffmpeg_bin}'): install ffmpeg to extract MP3 audio")
            } else {
                format!("failed to start '{ffmpeg_bin}': {err}")
            };
            return Err(message);
        }
    };

    let stderr = match child.stderr.take() {
        Some(stderr) => {
            let buffer = read_capped_and_drain(stderr, STDERR_CAP).unwrap_or_default();
            String::from_utf8_lossy(&buffer).trim().to_string()
        }
        None => String::new(),
    };

    let status = match child.wait() {
        Ok(status) => status,
        Err(err) => {
            let _ = fs::remove_file(&part_path);
            return Err(format!("failed to wait for '{ffmpeg_bin}': {err}"));
        }
    };

    if !status.success() {
        let _ = fs::remove_file(&part_path);
        let mut message = format!("MP3 extraction failed ({status})");
        if !stderr.is_empty() {
            message.push_str(&format!(": {stderr}"));
        }
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("libmp3lame") || lower.contains("encoder") {
            message.push_str(" (MP3 encoding requires ffmpeg with libmp3lame support)");
        }
        return Err(message);
    }

    if !part_path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() > 0)
    {
        let _ = fs::remove_file(&part_path);
        return Err("ffmpeg reported success but produced no output file".into());
    }

    crate::local::move_unique(&part_path, dir, stem, "mp3").map_err(|err| {
        let _ = fs::remove_file(&part_path);
        format!("failed to finalize MP3 output: {err}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "flyplayer-mp4-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn part_files_are_exclusive_and_adjacent() {
        let dir = temp_dir("exclusive");
        let first = reserve_part(&dir).unwrap();
        fs::write(&first, b"still owned").unwrap();
        let second = reserve_part(&dir).unwrap();
        assert_ne!(first, second);
        assert_eq!(second.parent(), Some(dir.as_path()));
        assert_eq!(fs::read(first).unwrap(), b"still owned");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_binary_reports_ffmpeg_and_cleans_part() {
        let dir = temp_dir("missing-bin");
        let input = dir.join("song.mp4");
        fs::write(&input, b"fake mp4 bytes").unwrap();
        let part = dir.join(".song.mp3.part");
        fs::write(&part, b"stale partial output").unwrap();

        let error =
            extract_mp3_with_bin("flyplayer-definitely-missing-ffmpeg", &input).unwrap_err();
        assert!(error.to_ascii_lowercase().contains("ffmpeg"));
        assert_eq!(fs::read(part).unwrap(), b"stale partial output");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn non_zero_exit_cleans_part() {
        let dir = temp_dir("non-zero-exit");
        let input = dir.join("song.mp4");
        fs::write(&input, b"fake mp4 bytes").unwrap();
        let part = dir.join(".song.mp3.part");
        let final_path = dir.join("song.mp3");
        fs::write(&part, b"stale partial output").unwrap();

        #[cfg(unix)]
        let bin = "sh";
        #[cfg(windows)]
        let bin = "where.exe";
        let error = extract_mp3_with_bin(bin, &input).unwrap_err();
        assert!(error.contains("MP3 extraction failed"));
        assert_eq!(fs::read(part).unwrap(), b"stale partial output");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        assert!(!final_path.exists());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn busy_extractor_rejects_second_start() {
        let extractor = Mp4Extractor::new();
        assert!(!extractor.is_busy());
        extractor.busy.store(true, Ordering::SeqCst);

        let error = extractor
            .start(PathBuf::from("/tmp/unused.mp4"), |_| {})
            .unwrap_err();
        assert_eq!(error, "MP3 extraction already in progress");
    }

    #[cfg(unix)]
    #[test]
    fn large_stderr_is_drained_without_sigpipe_failure() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("large-stderr");
        let input = dir.join("song.mp4");
        fs::write(&input, b"fake mp4").unwrap();
        let script = dir.join("fake-ffmpeg");
        fs::write(
            &script,
            "#!/bin/sh\nwhile [ \"$#\" -gt 3 ]; do shift; done\n[ \"$1 $2\" = \"-f mp3\" ] || exit 42\nout=$3\nhead -c 131072 /dev/zero | tr '\\0' e >&2\nprintf ok > \"$out\"\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let existing = dir.join("song.mp3");
        fs::write(&existing, b"my original").unwrap();
        let final_path = extract_mp3_with_bin(script.to_str().unwrap(), &input).unwrap();
        assert_eq!(fs::read(&existing).unwrap(), b"my original");
        assert_eq!(final_path, dir.join("song (2).mp3"));
        assert_eq!(fs::read(&final_path).unwrap(), b"ok");
        let _ = fs::remove_dir_all(dir);
    }
}
