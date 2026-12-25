use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::types::Track;

const AUDIO_EXTS: &[&str] = &["mp3", "m4a", "mp4", "flac", "wav", "ogg", "opus"];
const SMALL_FILE_LIMIT: u64 = 192 * 1024;
const FINGERPRINT_CHUNK: u64 = 64 * 1024;
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Computes a deterministic, dependency-free content fingerprint.
///
/// Small files are hashed in full. Larger files hash three fixed 64 KiB
/// windows (start, middle, end) followed by the file size, so reading a huge
/// file never requires buffering it whole.
pub fn compute_file_fingerprint(path: &Path) -> io::Result<(u64, String)> {
    let byte_size = fs::metadata(path)?.len();
    let mut hash = FNV_OFFSET_BASIS;

    if byte_size <= SMALL_FILE_LIMIT {
        let data = fs::read(path)?;
        hash = fnv1a_update(hash, &data);
    } else {
        let mut file = File::open(path)?;
        let chunk = FINGERPRINT_CHUNK as usize;
        let mut buffer = vec![0u8; chunk];
        let offsets = [
            0,
            byte_size / 2 - FINGERPRINT_CHUNK / 2,
            byte_size - FINGERPRINT_CHUNK,
        ];

        for offset in offsets {
            file.seek(SeekFrom::Start(offset))?;
            let mut filled = 0;
            while filled < chunk {
                let read = file.read(&mut buffer[filled..])?;
                if read == 0 {
                    break;
                }
                filled += read;
            }
            hash = fnv1a_update(hash, &buffer[..filled]);
        }

        hash = fnv1a_update(hash, &byte_size.to_le_bytes());
    }

    Ok((byte_size, format!("{hash:016x}")))
}

#[derive(Debug, Clone)]
enum CachedFingerprint {
    Pending,
    Failed,
    Value(String),
}

/// Index of local tracks keyed by file size, with fingerprints computed only
/// when a size match makes them necessary.
#[derive(Debug, Clone)]
pub struct LocalIndex {
    tracks: Vec<Track>,
    sizes: Vec<Option<u64>>,
    fingerprints: Vec<CachedFingerprint>,
}

impl LocalIndex {
    pub fn from_tracks(tracks: &[Track]) -> Self {
        let sizes = tracks
            .iter()
            .map(|track| fs::metadata(&track.url).ok().map(|meta| meta.len()))
            .collect();
        Self {
            tracks: tracks.to_vec(),
            sizes,
            fingerprints: vec![CachedFingerprint::Pending; tracks.len()],
        }
    }

    pub fn resolve_match(&mut self, byte_size: u64, fingerprint: &str) -> Option<Track> {
        if fingerprint.is_empty() {
            return None;
        }

        for index in 0..self.tracks.len() {
            if self.sizes[index] != Some(byte_size) {
                continue;
            }

            if matches!(self.fingerprints[index], CachedFingerprint::Pending) {
                self.fingerprints[index] =
                    match compute_file_fingerprint(Path::new(&self.tracks[index].url)) {
                        Ok((_, hash)) => CachedFingerprint::Value(hash),
                        Err(_) => CachedFingerprint::Failed,
                    };
            }

            if let CachedFingerprint::Value(hash) = &self.fingerprints[index] {
                if hash == fingerprint {
                    return Some(self.tracks[index].clone());
                }
            }
        }

        None
    }
}

#[cfg(unix)]
pub fn default_music_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_MUSIC_DIR") {
        let p = PathBuf::from(xdg);
        if p.is_dir() {
            return p;
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let music = PathBuf::from(&home).join("Music");
        if music.is_dir() {
            return music;
        }
        return PathBuf::from(home);
    }
    PathBuf::from(".")
}

#[cfg(windows)]
pub fn default_music_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .filter(|path| !path.is_empty())
        .map(|home| PathBuf::from(home).join("Music"))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn track_from_local_path(path: &Path) -> Track {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown")
        .to_string();
    let (fallback_artist, fallback_title) = match stem.split_once(" - ") {
        Some((a, t)) => (a.trim().to_string(), t.trim().to_string()),
        None => ("Local".to_string(), stem),
    };
    let tags = crate::local_tags::read_local_tags(path);
    let title = tags
        .title
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(fallback_title);
    let artist = tags
        .artist
        .filter(|a| !a.trim().is_empty())
        .unwrap_or(fallback_artist);
    let url = path.to_string_lossy().into_owned();
    let art_url = if tags.has_cover {
        format!("local-art://{url}")
    } else {
        String::new()
    };
    Track {
        id: url.clone(),
        title,
        artist,
        url,
        art_url,
        duration: 0,
        source: "Local".to_string(),
        ..Track::default()
    }
}

/// Normalizes a track title into a safe filename stem.
#[allow(dead_code)]
pub fn sanitize_track_title(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| *ch != '/' && *ch != '\0' && !ch.is_ascii_control())
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let stripped = collapsed.trim_start_matches('.').trim();

    let mut title = String::new();
    for ch in stripped.chars() {
        if title.len() + ch.len_utf8() > 120 {
            break;
        }
        title.push(ch);
    }

    let title = title.trim_end();
    if title.is_empty() {
        "Untitled".into()
    } else {
        title.into()
    }
}

/// Returns a non-colliding path in `dir`, preserving `ext` and `current_path`.
#[allow(dead_code)]
pub fn unique_rename_target(dir: &Path, stem: &str, ext: &str, current_path: &Path) -> PathBuf {
    let ext = ext.trim_start_matches('.');
    let build = |suffix: Option<usize>| {
        let name = match suffix {
            Some(n) => format!("{stem} ({n})"),
            None => stem.to_string(),
        };
        if ext.is_empty() {
            dir.join(name)
        } else {
            dir.join(format!("{name}.{ext}"))
        }
    };

    let first = build(None);
    if first == current_path || !first.exists() {
        return first;
    }

    let mut n = 2;
    loop {
        let candidate = build(Some(n));
        if candidate == current_path || !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Renames a local file without rewriting its contents or metadata.
#[allow(dead_code)]
pub fn rename_local_file(old_path: &Path, new_title: &str) -> io::Result<(PathBuf, String)> {
    let title = sanitize_track_title(new_title);
    let ext = old_path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let dir = old_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let new_path = unique_rename_target(dir, &title, ext, old_path);
    fs::rename(old_path, &new_path)?;
    Ok((new_path, title))
}

pub fn scan_folder(root: &Path) -> Vec<Track> {
    let mut tracks = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !AUDIO_EXTS.iter().any(|a| ext.eq_ignore_ascii_case(a)) {
                continue;
            }
            tracks.push(track_from_local_path(&path));
        }
    }

    tracks.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    tracks
}

#[cfg(unix)]
fn run_dialog(cmds: Vec<(&str, Vec<String>, Option<&Path>)>) -> Option<PathBuf> {
    for (bin, args, cwd) in cmds {
        let mut cmd = std::process::Command::new(bin);
        cmd.args(&args);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return Some(PathBuf::from(s));
                }
            }
            return None;
        }
    }
    None
}

#[cfg(unix)]
pub fn pick_folder_dialog(start_dir: &Path) -> Option<PathBuf> {
    run_dialog(vec![
        (
            "zenity",
            vec![
                "--file-selection".into(),
                "--directory".into(),
                "--title=Select Music Folder".into(),
            ],
            Some(start_dir),
        ),
        (
            "kdialog",
            vec![
                "--getexistingdirectory".into(),
                start_dir.to_string_lossy().into_owned(),
            ],
            None,
        ),
    ])
}

#[cfg(unix)]
pub fn pick_image_dialog(start_dir: &Path) -> Option<PathBuf> {
    run_dialog(vec![
        (
            "zenity",
            vec![
                "--file-selection".into(),
                "--title=Select Wallpaper Image".into(),
                "--file-filter=*.png *.jpg *.jpeg *.webp".into(),
            ],
            Some(start_dir),
        ),
        (
            "kdialog",
            vec![
                "--getopenfilename".into(),
                start_dir.to_string_lossy().into_owned(),
                "*.png *.jpg *.jpeg *.webp".into(),
            ],
            None,
        ),
    ])
}

#[cfg(windows)]
fn run_windows_dialog(script: &str, start_dir: &Path) -> Option<PathBuf> {
    let script = format!(
        "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
         Add-Type -AssemblyName System.Windows.Forms; {script}"
    );
    let mut command = std::process::Command::new("powershell");
    crate::types::hide_window(&mut command);
    let output = command
        .args(["-NoProfile", "-STA", "-Command", &script])
        .env("FLYPLAYER_DIALOG_START_DIR", start_dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

#[cfg(windows)]
pub fn pick_folder_dialog(start_dir: &Path) -> Option<PathBuf> {
    run_windows_dialog(
        "$dialog = New-Object System.Windows.Forms.FolderBrowserDialog; \
         $dialog.Description = 'Select Music Folder'; \
         $dialog.SelectedPath = $env:FLYPLAYER_DIALOG_START_DIR; \
         if ($dialog.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { \
             [Console]::Write($dialog.SelectedPath) \
         }; $dialog.Dispose()",
        start_dir,
    )
}

#[cfg(windows)]
pub fn pick_image_dialog(start_dir: &Path) -> Option<PathBuf> {
    run_windows_dialog(
        "$dialog = New-Object System.Windows.Forms.OpenFileDialog; \
         $dialog.Title = 'Select Wallpaper Image'; \
         $dialog.InitialDirectory = $env:FLYPLAYER_DIALOG_START_DIR; \
         $dialog.Filter = 'Images (*.png;*.jpg;*.jpeg;*.webp)|*.png;*.jpg;*.jpeg;*.webp'; \
         if ($dialog.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { \
             [Console]::Write($dialog.FileName) \
         }; $dialog.Dispose()",
        start_dir,
    )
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
            "flyplayer-local-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scan_folder_includes_mp4_files() {
        let dir = temp_dir("mp4-scan");
        let path = dir.join("Some Artist - Some Title.mp4");
        fs::write(&path, b"fake mp4 bytes").unwrap();

        let tracks = scan_folder(&dir);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].artist, "Some Artist");
        assert_eq!(tracks[0].title, "Some Title");
        assert_eq!(tracks[0].source, "Local");
        assert_eq!(tracks[0].url, path.to_string_lossy().into_owned());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn mp4_files_fingerprint_and_match_in_local_index() {
        let dir = temp_dir("mp4-fingerprint");
        let bytes = b"identical mp4 bytes for fingerprint matching";
        let first = dir.join("first.mp4");
        let second = dir.join("second.mp4");
        fs::write(&first, bytes).unwrap();
        fs::write(&second, bytes).unwrap();

        let track = track_from_local_path(&second);
        let mut index = LocalIndex::from_tracks(std::slice::from_ref(&track));
        let (byte_size, fingerprint) = compute_file_fingerprint(&first).unwrap();
        let matched = index.resolve_match(byte_size, &fingerprint).unwrap();

        assert_eq!(matched.url, track.url);
        assert_eq!(matched.title, "second");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sanitizes_track_titles() {
        assert_eq!(
            sanitize_track_title("  ../../etc/passwd\t\u{0}\u{1}  "),
            "etcpasswd"
        );
        assert_eq!(sanitize_track_title("Hello   world\n"), "Hello world");
        assert_eq!(sanitize_track_title("..."), "Untitled");
        assert_eq!(sanitize_track_title(""), "Untitled");

        let long = "é".repeat(100);
        let trimmed = sanitize_track_title(&long);
        assert!(trimmed.len() <= 120);
        assert_eq!(trimmed.chars().count(), 60);
    }

    #[test]
    fn unique_rename_target_appends_collision_suffix() {
        let dir = temp_dir("rename-collision");
        let first = dir.join("Song.mp3");
        fs::write(&first, b"one").unwrap();

        assert_eq!(
            unique_rename_target(&dir, "Song", "mp3", Path::new("/elsewhere/Song.mp3")),
            dir.join("Song (2).mp3")
        );
        fs::write(dir.join("Song (2).mp3"), b"two").unwrap();
        assert_eq!(
            unique_rename_target(&dir, "Song", "mp3", Path::new("/elsewhere/Song.mp3")),
            dir.join("Song (3).mp3")
        );
        assert_eq!(unique_rename_target(&dir, "Song", "mp3", &first), first);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_local_file_preserves_bytes_and_fingerprint() {
        let dir = temp_dir("rename-bytes");
        let old = dir.join("old.mp3");
        let bytes = b"ID3 fake audio payload that must not change";
        fs::write(&old, bytes).unwrap();
        let before = compute_file_fingerprint(&old).unwrap();

        let (new_path, title) = rename_local_file(&old, "New / Title").unwrap();

        assert_eq!(title, "New Title");
        assert_eq!(new_path, dir.join("New Title.mp3"));
        assert!(!old.exists());
        assert_eq!(fs::read(&new_path).unwrap(), bytes);
        assert_eq!(compute_file_fingerprint(&new_path).unwrap(), before);

        let _ = fs::remove_dir_all(dir);
    }
}
