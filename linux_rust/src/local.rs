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

#[derive(Debug, PartialEq, Eq)]
struct FileIdentity {
    id: (u64, u64),
    size: u64,
    modified: std::time::SystemTime,
    created: Option<std::time::SystemTime>,
}

#[cfg(unix)]
fn file_id(_path: &Path, metadata: &fs::Metadata) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn file_id(path: &Path, _metadata: &fs::Metadata) -> io::Result<(u64, u64)> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    #[repr(C)]
    #[derive(Default)]
    struct FileInfo {
        attributes: u32,
        times: [u32; 6],
        volume: u32,
        size: [u32; 2],
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(handle: *mut std::ffi::c_void, info: *mut FileInfo) -> i32;
    }
    // FILE_FLAG_BACKUP_SEMANTICS permits directory handles. No data access required.
    let file = File::options()
        .access_mode(0)
        .custom_flags(0x0200_0000)
        .open(path)?;
    let mut info = FileInfo::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.volume as u64,
        (info.index_high as u64) << 32 | info.index_low as u64,
    ))
}

impl FileIdentity {
    fn read(path: &Path) -> io::Result<Self> {
        let metadata = path.symlink_metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a regular file",
            ));
        }
        Ok(Self {
            id: file_id(path, &metadata)?,
            size: metadata.len(),
            modified: metadata.modified()?,
            created: metadata.created().ok(),
        })
    }
}

pub const FILE_CHANGED: &str = "The selected track changed. Select it again to confirm.";

/// The queue can be replaced while a confirmation dialog is open.
pub struct ConfirmedFile {
    pub track: Track,
    identity: FileIdentity,
}

impl ConfirmedFile {
    pub fn capture(track: &Track) -> io::Result<Self> {
        Ok(Self {
            track: track.clone(),
            identity: FileIdentity::read(Path::new(&track.url))?,
        })
    }

    pub fn matches_row(&self, row: Option<&Track>) -> bool {
        row.is_some_and(|row| {
            self.track.url == row.url && self.track.id == row.id && self.track.source == row.source
        })
    }

    pub fn revalidate(&self) -> io::Result<()> {
        if FileIdentity::read(Path::new(&self.track.url)).is_ok_and(|id| id == self.identity) {
            Ok(())
        } else {
            Err(io::Error::other(FILE_CHANGED))
        }
    }

    pub fn delete(&self) -> io::Result<()> {
        self.revalidate()?;
        fs::remove_file(&self.track.url)
    }

    pub fn rename(&self, new_title: &str) -> io::Result<(PathBuf, String)> {
        let old = Path::new(&self.track.url);
        let title = sanitize_track_title(new_title);
        let ext = old.extension().and_then(|e| e.to_str()).unwrap_or("");
        let dir = old.parent().unwrap_or_else(|| Path::new("."));
        let new_path = move_unique_checked(old, dir, &title, ext, || self.revalidate())?;
        Ok((new_path, title))
    }
}

/// Normalizes a track title into a safe filename stem.
pub fn sanitize_track_title(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_ascii_control() && !r#"<>:"/\|?*"#.contains(*ch))
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let stem = collapsed.trim_start_matches(['.', ' ']);
    fit_stem(if stem.is_empty() { "Untitled" } else { stem }, 120, 240)
        .unwrap_or_else(|| "Untitled".into())
}

fn fit_stem(stem: &str, units: usize, bytes: usize) -> Option<String> {
    let mut remaining = units;
    let mut title = String::new();
    for ch in stem.chars() {
        if remaining < ch.len_utf16() || title.len() + ch.len_utf8() > bytes {
            break;
        }
        remaining -= ch.len_utf16();
        title.push(ch);
    }
    title.truncate(title.trim_end_matches([' ', '.']).len());
    let device = title.split('.').next()?.trim_end().to_ascii_uppercase();
    if matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || matches!(
            device.as_bytes(),
            [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
        )
    {
        if remaining == 0 || title.len() == bytes {
            title.pop();
        }
        title.insert(0, '_');
        title.truncate(title.trim_end_matches([' ', '.']).len());
    }
    (!title.is_empty()).then_some(title)
}

/// The filesystem arbitrates collisions, including case aliases on Windows.
#[cfg(target_os = "linux")]
fn move_no_replace(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let source = std::ffi::CString::new(source.as_os_str().as_bytes())?;
    let target = std::ffi::CString::new(target.as_os_str().as_bytes())?;
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn move_no_replace(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileW(source: *const u16, target: *const u16) -> i32;
    }
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    if unsafe { MoveFileW(wide(source).as_ptr(), wide(target).as_ptr()) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn move_no_replace(source: &Path, target: &Path) -> io::Result<()> {
    fs::hard_link(source, target)?;
    fs::remove_file(source)
}

pub fn move_unique(source: &Path, dir: &Path, stem: &str, ext: &str) -> io::Result<PathBuf> {
    move_unique_checked(source, dir, stem, ext, || Ok(()))
}

fn move_unique_checked(
    source: &Path,
    dir: &Path,
    stem: &str,
    ext: &str,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<PathBuf> {
    let extension = if ext.is_empty() {
        String::new()
    } else {
        format!(".{ext}")
    };
    #[cfg(windows)]
    let absolute = std::path::absolute(if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    })?;
    #[cfg(windows)]
    let parent_len = absolute.to_string_lossy().encode_utf16().count() + 1;
    #[cfg(not(windows))]
    let parent_len = 0;
    for n in 1usize.. {
        let tail = if n == 1 {
            extension.clone()
        } else {
            format!(" ({n}){extension}")
        };
        // MAX_PATH includes the terminating NUL. Reserve the suffix before truncating.
        let units = 259usize.saturating_sub(parent_len + tail.encode_utf16().count());
        let name = fit_stem(stem, units, 255usize.saturating_sub(tail.len())).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Destination path too long")
        })?;
        let target = dir.join(format!("{name}{tail}"));
        check()?;
        if source == target {
            return Ok(target);
        }
        match move_no_replace(source, &target) {
            Ok(()) => return Ok(target),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// Only a successful exclusive create gives a worker cleanup rights.
pub struct StagingDir(pub PathBuf, (u64, u64));

impl StagingDir {
    pub fn reserve(dir: &Path, kind: &str) -> io::Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(dir)?;
        let builder = &mut fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        loop {
            let path = dir.join(format!(
                ".flyplayer-{kind}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match builder.create(&path) {
                Ok(()) => {
                    let id = file_id(&path, &path.symlink_metadata()?)?;
                    return Ok(Self(path, id));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if self
            .0
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_dir() && file_id(&self.0, &meta).is_ok_and(|id| id == self.1))
        {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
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
            // Track URLs are UTF-8. A lossy replacement could target another file.
            if path.to_str().is_none() {
                continue;
            }
            if path.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(".flyplayer-tiktok-")
                    || name.starts_with(".flyplayer-download-")
                {
                    continue;
                }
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

        let long = "é".repeat(200);
        let trimmed = sanitize_track_title(&long);
        assert_eq!(trimmed.encode_utf16().count(), 120);
    }

    #[test]
    fn windows_names_and_unicode_budgets() {
        for name in [
            "cOn", "PRN.abc", "Aux", "nul", "Com1", "COM9", "LPT1", "lPt9.txt",
        ] {
            assert_eq!(sanitize_track_title(name), format!("_{name}"));
        }
        assert_eq!(sanitize_track_title(r#"שיר<>:"/\|?* 演奏. . "#), "שיר 演奏");
        assert_eq!(sanitize_track_title("com10"), "com10");
        assert_eq!(fit_stem("COM1a", 4, 255).unwrap(), "_COM");
        assert_eq!(fit_stem("שיר🎵演奏", 6, 255).unwrap(), "שיר🎵演");
    }

    #[cfg(windows)]
    #[test]
    fn move_unique_does_not_replace_case_aliases() {
        let dir = temp_dir("case-collision");
        let part = dir.join(".part");
        let existing = dir.join("Song.MP3");
        fs::write(&part, b"new").unwrap();
        fs::write(&existing, b"old").unwrap();
        let alias = dir.join("song.mp3").exists();
        let published = move_unique(&part, &dir, "song", "mp3").unwrap();
        if alias {
            assert_eq!(published, dir.join("song (2).mp3"));
        }
        assert_eq!(fs::read(existing).unwrap(), b"old");
        assert_eq!(fs::read(published).unwrap(), b"new");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn move_unique_preserves_collisions() {
        let dir = temp_dir("rename-collision");
        let first = dir.join("Song.mp3");
        let part = dir.join(".part");
        fs::write(&first, b"one").unwrap();
        fs::write(dir.join("Song (2).mp3"), b"two").unwrap();
        fs::write(&part, b"three").unwrap();
        assert_eq!(
            move_unique(&part, &dir, "Song", "mp3").unwrap(),
            dir.join("Song (3).mp3")
        );
        assert_eq!(fs::read(&first).unwrap(), b"one");
        assert_eq!(move_unique(&first, &dir, "Song", "mp3").unwrap(), first);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn scan_never_substitutes_a_different_utf8_path() {
        use std::os::unix::ffi::OsStrExt;
        let dir = temp_dir("utf8");
        fs::write(
            dir.join(std::ffi::OsStr::from_bytes(b"song\xff.mp3")),
            b"one",
        )
        .unwrap();
        fs::write(dir.join("song�.mp3"), b"two").unwrap();
        assert_eq!(scan_folder(&dir).len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn replaced_staging_directory_is_not_removed() {
        let dir = temp_dir("replaced");
        let job = StagingDir::reserve(&dir, "tiktok").unwrap();
        let path = job.0.clone();
        fs::rename(&path, dir.join("moved")).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("mine"), b"keep").unwrap();
        drop(job);
        assert_eq!(fs::read(path.join("mine")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn pending_actions_reject_row_changes_and_same_path_replacements() {
        let dir = temp_dir("pending");
        let path = dir.join("Song.mp3");
        let other = dir.join("Other.mp3");
        fs::write(&path, b"same").unwrap();
        fs::write(&other, b"same").unwrap();
        let track = track_from_local_path(&path);
        let pending = ConfirmedFile::capture(&track).unwrap();
        assert!(pending.matches_row(Some(&track)));
        assert!(!pending.matches_row(None));
        assert!(!pending.matches_row(Some(&track_from_local_path(&other))));
        let mut replaced = track.clone();
        replaced.id = "changed".into();
        assert!(!pending.matches_row(Some(&replaced)));
        fs::rename(&path, dir.join("original.mp3")).unwrap();
        fs::rename(&other, &path).unwrap();
        assert!(pending.delete().is_err());
        assert!(pending.rename("renamed").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"same");
        assert!(!dir.join("renamed.mp3").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_local_file_preserves_bytes_and_fingerprint() {
        let dir = temp_dir("rename-bytes");
        let old = dir.join("old.mp3");
        let bytes = b"ID3 fake audio payload that must not change";
        fs::write(&old, bytes).unwrap();
        let before = compute_file_fingerprint(&old).unwrap();

        let (new_path, title) = ConfirmedFile::capture(&track_from_local_path(&old))
            .unwrap()
            .rename("New / Title")
            .unwrap();

        assert_eq!(title, "New Title");
        assert_eq!(new_path, dir.join("New Title.mp3"));
        assert!(!old.exists());
        assert_eq!(fs::read(&new_path).unwrap(), bytes);
        assert_eq!(compute_file_fingerprint(&new_path).unwrap(), before);

        let _ = fs::remove_dir_all(dir);
    }
}
