//! Local tag editing through ffmpeg, with adjacent output and atomic replacement.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::local_tags;
use crate::types::hide_window;

const LOCKED_FILE_ERROR: &str =
    "Cannot edit tags while file is playing or locked. Stop playback and try again.";
pub const OGG_EDIT_ERROR: &str =
    "Editing Ogg/Opus tags is disabled to preserve embedded cover art.";
const MP4_COVER_ERROR: &str = "Cannot safely replace .mp4 cover art without losing other streams. Save text tags without a cover image.";
const STDERR_CAP: u64 = 4096;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditableTags {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub has_cover: bool,
}

fn tag_extension(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "mp3" | "flac" | "m4a" | "mp4" | "ogg" | "opus"
    )
    .then_some(ext)
}

#[cfg(test)]
fn is_supported_tag_ext(path: &Path) -> bool {
    check_edit_support(path, None).is_ok()
}

/// Reuses the bounded header scan; absent or unsupported tags stay empty.
/// Ogg/Opus comments currently use this empty-tag fallback.
pub fn read_editable_tags(path: &Path) -> EditableTags {
    let tags = local_tags::read_local_tags(path);
    EditableTags {
        title: tags.title.unwrap_or_default(),
        artist: tags.artist.unwrap_or_default(),
        album: tags.album.unwrap_or_default(),
        has_cover: tags.has_cover,
    }
}

/// Keeps output beside the input and preserves its extension for muxer selection.
fn temp_tag_path(path: &Path, sequence: u64) -> Result<PathBuf, String> {
    let stem = path
        .file_stem()
        .filter(|stem| !stem.is_empty())
        .ok_or_else(|| "Cannot create tag output: input path has no file stem".to_string())?;
    let ext = path
        .extension()
        .filter(|ext| !ext.is_empty())
        .ok_or_else(|| "Cannot create tag output: input path has no extension".to_string())?;
    let mut name = OsString::from(".");
    name.push(stem);
    name.push(format!(".tagtmp.{}.{sequence}.", std::process::id()));
    name.push(ext);
    Ok(path.with_file_name(name))
}

fn reserve_tag_output(path: &Path, sequence: &AtomicU64) -> Result<PathBuf, String> {
    loop {
        let tmp = temp_tag_path(path, sequence.fetch_add(1, Ordering::Relaxed))?;
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(_) => return Ok(tmp),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(tag_io_error("Cannot reserve tag output", err)),
        }
    }
}

pub fn check_edit_support(path: &Path, cover: Option<&Path>) -> Result<String, String> {
    match tag_extension(path).as_deref() {
        Some("ogg" | "opus") => Err(OGG_EDIT_ERROR.into()),
        Some("mp4") if cover.is_some() => Err(MP4_COVER_ERROR.into()),
        Some(ext) => Ok(ext.to_owned()),
        None => Err("Unsupported audio extension. Use .mp3, .flac, .m4a, or .mp4.".into()),
    }
}

fn path_arg(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("Path is not valid UTF-8: '{}'", path.display()))
}

fn validate_cover(path: &Path) -> Result<(), String> {
    let metadata = fs::metadata(path).map_err(|err| {
        format!(
            "Cannot read cover image '{}': {err}. Choose an existing image file.",
            path.display()
        )
    })?;
    if !metadata.is_file() {
        return Err("Cover image must be a regular file, not a directory".into());
    }
    if metadata.len() == 0 {
        return Err("Cover image is empty. Choose a non-empty image file.".into());
    }
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp") {
        return Ok(());
    }

    // Only inspect a signature, even when the image is very large.
    let mut prefix = [0; 12];
    let count = metadata.len().min(prefix.len() as u64) as usize;
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut prefix[..count]))
        .map_err(|err| format!("Cannot read cover image '{}': {err}", path.display()))?;
    let bytes = &prefix[..count];
    if bytes.starts_with(b"\xFF\xD8\xFF")
        || bytes.starts_with(b"\x89PNG\r\n\x1A\n")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
    {
        Ok(())
    } else {
        Err("Unrecognized cover image. Choose a JPG, JPEG, PNG, or WebP file.".into())
    }
}

pub fn build_ffmpeg_tag_args(
    input: &Path,
    output: &Path,
    title: &str,
    artist: &str,
    album: &str,
    cover_image_path: Option<&Path>,
) -> Result<Vec<String>, String> {
    let ext = check_edit_support(input, cover_image_path)?;
    if let Some(cover) = cover_image_path {
        validate_cover(cover)?;
    }

    let mut args = vec![
        "-y".into(),
        "-v".into(),
        "error".into(),
        "-i".into(),
        path_arg(input)?,
    ];
    if let Some(cover) = cover_image_path {
        args.extend(["-i".into(), path_arg(cover)?]);
        args.extend(
            [
                "-map",
                "0:a",
                "-map",
                "1:v",
                "-c:a",
                "copy",
                "-c:v",
                "mjpeg",
                "-vf",
                "scale='min(600,iw)':'min(600,ih)':force_original_aspect_ratio=decrease",
                "-q:v",
                "3",
                "-disposition:v:0",
                "attached_pic",
            ]
            .map(str::to_owned),
        );
        if ext == "mp3" {
            args.extend(
                [
                    "-id3v2_version",
                    "3",
                    "-metadata:s:v",
                    "title=Album cover",
                    "-metadata:s:v",
                    "comment=Cover (front)",
                ]
                .map(str::to_owned),
            );
        }
    } else {
        let mapping: &[&str] = match ext.as_str() {
            "mp3" => &["-map", "0", "-c", "copy", "-id3v2_version", "3"],
            _ => &["-map", "0", "-c", "copy"],
        };
        args.extend(mapping.iter().map(|arg| (*arg).to_owned()));
    }
    args.extend([
        "-metadata".into(),
        format!("title={title}"),
        "-metadata".into(),
        format!("artist={artist}"),
        "-metadata".into(),
        format!("album={album}"),
        path_arg(output)?,
    ]);
    Ok(args)
}

fn tag_io_error(action: &str, err: io::Error) -> String {
    if matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock
    ) || (cfg!(windows) && matches!(err.raw_os_error(), Some(32 | 33)))
    {
        LOCKED_FILE_ERROR.into()
    } else {
        format!("{action}: {err}")
    }
}

pub fn write_local_metadata(
    path: &Path,
    title: &str,
    artist: &str,
    album: &str,
    cover_image_path: Option<&Path>,
) -> Result<(), String> {
    write_local_metadata_with_bin("ffmpeg", path, title, artist, album, cover_image_path)
}

pub fn write_local_metadata_with_bin(
    ffmpeg_bin: &str,
    path: &Path,
    title: &str,
    artist: &str,
    album: &str,
    cover_image_path: Option<&Path>,
) -> Result<(), String> {
    static NEXT_OUTPUT: AtomicU64 = AtomicU64::new(0);
    check_edit_support(path, cover_image_path)?;
    if !path.is_file() {
        return Err(format!(
            "Cannot edit tags: '{}' is missing or is not a regular file",
            path.display()
        ));
    }
    let tmp_path = reserve_tag_output(path, &NEXT_OUTPUT)?;
    let result = (|| {
        let args = build_ffmpeg_tag_args(path, &tmp_path, title, artist, album, cover_image_path)?;
        // Do not truncate the input or hold the probe handle during replacement.
        drop(
            OpenOptions::new()
                .write(true)
                .open(path)
                .map_err(|err| tag_io_error("Cannot open audio file for writing", err))?,
        );
        let mut cmd = Command::new(ffmpeg_bin);
        hide_window(&mut cmd);
        let mut child = cmd
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    format!("ffmpeg not found ('{ffmpeg_bin}'). Install ffmpeg to edit local tags.")
                } else {
                    tag_io_error(&format!("Cannot start '{ffmpeg_bin}'"), err)
                }
            })?;
        let mut diagnostics = Vec::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr
                .by_ref()
                .take(STDERR_CAP)
                .read_to_end(&mut diagnostics);
            // Drain the rest so a verbose child cannot block or lose its pipe.
            let _ = io::copy(&mut stderr, &mut io::sink());
        }
        let status = child
            .wait()
            .map_err(|err| tag_io_error("Cannot wait for ffmpeg; try saving tags again", err))?;
        if !status.success() {
            let stderr = String::from_utf8_lossy(&diagnostics);
            let lower = stderr.to_ascii_lowercase();
            if [
                "permission denied",
                "operation not permitted",
                "access is denied",
                "sharing violation",
                "used by another process",
                "file is locked",
                "resource temporarily unavailable",
            ]
            .iter()
            .any(|message| lower.contains(message))
            {
                return Err(LOCKED_FILE_ERROR.into());
            }
            return Err(format!(
                "ffmpeg failed to save tags ({status}): {}. Check that the audio file is valid and its folder is writable.",
                stderr.trim()
            ));
        }
        let output = fs::metadata(&tmp_path).map_err(|err| {
            tag_io_error(
                "ffmpeg produced no readable tag output; try saving again",
                err,
            )
        })?;
        if !output.is_file() || output.len() == 0 {
            return Err(
                "ffmpeg produced an empty or invalid tag output file; try saving again".into(),
            );
        }
        fs::rename(&tmp_path, path).map_err(|err| {
            tag_io_error(
                "Cannot replace audio file; check that its folder is writable",
                err,
            )
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "flyplayer-tag-write-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn assert_no_temp(&self) {
            assert!(!fs::read_dir(&self.0).unwrap().any(|item| item
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tagtmp.")));
        }

        fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn supported_extensions_are_case_insensitive() {
        for ext in ["mp3", "FLAC", "m4A", "Mp4"] {
            assert!(is_supported_tag_ext(Path::new(&format!("song.{ext}"))));
        }
        for path in [
            "song.wav",
            "song.aac",
            "song.mp3.bak",
            "song",
            ".mp3",
            "song.",
            "/",
        ] {
            assert!(!is_supported_tag_ext(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn temp_paths_are_adjacent_hidden_and_preserve_the_extension() {
        for (input, expected) in [
            ("foo.mp3", ".foo.tagtmp.mp3"),
            ("music/foo.flac", "music/.foo.tagtmp.flac"),
            ("music/Artist - Song.MP3", "music/.Artist - Song.tagtmp.MP3"),
            ("music/song.live.m4a", "music/.song.live.tagtmp.m4a"),
            ("music/演奏者.opus", "music/.演奏者.tagtmp.opus"),
        ] {
            assert_eq!(
                temp_tag_path(Path::new(input), 0).unwrap(),
                Path::new(
                    &expected.replace(".tagtmp.", &format!(".tagtmp.{}.0.", std::process::id()))
                )
            );
        }
        for input in ["", "/", "foo", "foo."] {
            assert!(temp_tag_path(Path::new(input), 0).is_err());
        }
    }

    #[test]
    fn reservation_skips_existing_files_and_other_operations() {
        let fixture = Fixture::new();
        let path = fixture.file("song.mp3", b"original");
        let counter = AtomicU64::new(0);
        let collision = temp_tag_path(&path, 0).unwrap();
        fs::write(&collision, b"unrelated").unwrap();
        let first = reserve_tag_output(&path, &counter).unwrap();
        let second = reserve_tag_output(&path, &counter).unwrap();
        assert_ne!(first, second);
        assert!(first.is_file() && second.is_file());
        assert_eq!(fs::read(collision).unwrap(), b"unrelated");
    }

    #[test]
    fn mp4_cover_rejected_before_any_file_access() {
        let input = Path::new("missing.MP4");
        let cover = Some(Path::new("missing.png"));
        assert_eq!(
            write_local_metadata(input, "", "", "", cover).unwrap_err(),
            MP4_COVER_ERROR
        );
        assert_eq!(
            build_ffmpeg_tag_args(input, input, "", "", "", cover).unwrap_err(),
            MP4_COVER_ERROR
        );
    }

    #[test]
    fn mp4_cover_rejection_preserves_audio_video_and_subtitles() {
        if ["ffmpeg", "ffprobe"]
            .iter()
            .any(|bin| Command::new(bin).arg("-version").output().is_err())
        {
            return;
        }
        let fixture = Fixture::new();
        let subtitle = fixture.file("caption.srt", b"1\n00:00:00,000 --> 00:00:00,100\nHello\n");
        let input = fixture.0.join("movie.mp4");
        let output = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=16x16:duration=0.1",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=d=0.1",
                "-i",
            ])
            .arg(subtitle)
            .args([
                "-map", "0:v", "-map", "1:a", "-map", "2:s", "-c:v", "mpeg4", "-c:a", "aac",
                "-c:s", "mov_text",
            ])
            .arg(&input)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let original = fs::read(&input).unwrap();
        let cover = fixture.file("cover.png", b"image");
        assert_eq!(
            write_local_metadata(&input, "", "", "", Some(&cover)).unwrap_err(),
            MP4_COVER_ERROR
        );
        assert_eq!(fs::read(&input).unwrap(), original);
        let streams = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type",
                "-of",
                "csv=p=0",
            ])
            .arg(input)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&streams.stdout)
                .lines()
                .collect::<Vec<_>>(),
            ["video", "audio", "subtitle"]
        );
    }

    #[test]
    fn text_only_args_preserve_streams_and_apply_all_metadata() {
        for (ext, mapping) in [
            (
                "MP3",
                strings(&["-map", "0", "-c", "copy", "-id3v2_version", "3"]),
            ),
            ("flac", strings(&["-map", "0", "-c", "copy"])),
            ("m4a", strings(&["-map", "0", "-c", "copy"])),
            ("mp4", strings(&["-map", "0", "-c", "copy"])),
        ] {
            let input = PathBuf::from(format!("Artist - Song.{ext}"));
            let output = temp_tag_path(&input, 0).unwrap();
            let args =
                build_ffmpeg_tag_args(&input, &output, "Title ' 🎵", "Artist=Name", "", None)
                    .unwrap();
            let mut expected = strings(&["-y", "-v", "error", "-i", input.to_str().unwrap()]);
            expected.extend(mapping);
            expected.extend(strings(&[
                "-metadata",
                "title=Title ' 🎵",
                "-metadata",
                "artist=Artist=Name",
                "-metadata",
                "album=",
                output.to_str().unwrap(),
            ]));
            assert_eq!(args, expected, "{ext}");
        }
    }

    #[test]
    fn cover_args_replace_art_and_copy_audio_for_supported_containers() {
        let fixture = Fixture::new();
        let cover = fixture.file("Album cover.PNG", b"image");
        for ext in ["mp3", "flac", "m4a"] {
            let input = PathBuf::from(format!("song.{ext}"));
            let output = temp_tag_path(&input, 0).unwrap();
            let args =
                build_ffmpeg_tag_args(&input, &output, "Title", "Artist", "Album", Some(&cover))
                    .unwrap();
            let mut expected = strings(&[
                "-y",
                "-v",
                "error",
                "-i",
                input.to_str().unwrap(),
                "-i",
                cover.to_str().unwrap(),
                "-map",
                "0:a",
                "-map",
                "1:v",
                "-c:a",
                "copy",
                "-c:v",
                "mjpeg",
                "-vf",
                "scale='min(600,iw)':'min(600,ih)':force_original_aspect_ratio=decrease",
                "-q:v",
                "3",
                "-disposition:v:0",
                "attached_pic",
            ]);
            if ext == "mp3" {
                expected.extend(strings(&[
                    "-id3v2_version",
                    "3",
                    "-metadata:s:v",
                    "title=Album cover",
                    "-metadata:s:v",
                    "comment=Cover (front)",
                ]));
            }
            expected.extend(strings(&[
                "-metadata",
                "title=Title",
                "-metadata",
                "artist=Artist",
                "-metadata",
                "album=Album",
                output.to_str().unwrap(),
            ]));
            assert_eq!(args, expected, "{ext}");
        }
    }

    #[test]
    fn ogg_and_opus_cover_rejection_is_exact_even_for_missing_images() {
        let fixture = Fixture::new();
        let valid = fixture.file("cover.jpg", b"image");
        let missing = fixture.0.join("missing.jpg");
        for ext in ["ogg", "OPUS"] {
            let bytes = b"OggS METADATA_BLOCK_PICTURE=art";
            let input = fixture.file(&format!("song.{ext}"), bytes);
            assert!(!is_supported_tag_ext(&input));
            assert_eq!(
                write_local_metadata_with_bin("unused-ffmpeg", &input, "new", "", "", None)
                    .unwrap_err(),
                OGG_EDIT_ERROR
            );
            assert_eq!(fs::read(&input).unwrap(), bytes);
            fixture.assert_no_temp();
            for cover in [&valid, &missing] {
                assert_eq!(
                    build_ffmpeg_tag_args(
                        &input,
                        &temp_tag_path(&input, 0).unwrap(),
                        "",
                        "",
                        "",
                        Some(cover)
                    )
                    .unwrap_err(),
                    OGG_EDIT_ERROR,
                );
            }
        }
    }

    #[test]
    fn cover_validation_rejects_missing_nonfile_empty_and_unknown_images() {
        let fixture = Fixture::new();
        let missing = fixture.0.join("missing.jpg");
        let directory = fixture.0.join("directory.png");
        fs::create_dir(&directory).unwrap();
        let empty = fixture.file("empty.jpeg", b"");
        let invalid = fixture.file("invalid.txt", b"not an image");
        let riff_audio = fixture.file("audio.bin", b"RIFF\x04\0\0\0WAVE");
        for (cover, message) in [
            (&missing, "existing image"),
            (&directory, "regular file"),
            (&empty, "empty"),
            (&invalid, "Unrecognized cover"),
            (&riff_audio, "Unrecognized cover"),
        ] {
            let error = build_ffmpeg_tag_args(
                Path::new("song.mp3"),
                Path::new("out.mp3"),
                "",
                "",
                "",
                Some(cover),
            )
            .unwrap_err();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn cover_validation_accepts_known_extensions_or_image_signatures() {
        let fixture = Fixture::new();
        for ext in ["JPG", "jpeg", "png", "WebP"] {
            let cover = fixture.file(&format!("cover.{ext}"), b"non-empty");
            assert!(build_ffmpeg_tag_args(
                Path::new("song.mp3"),
                Path::new("out.mp3"),
                "",
                "",
                "",
                Some(&cover)
            )
            .is_ok());
        }
        for (name, bytes) in [
            ("jpeg.bin", b"\xFF\xD8\xFF".as_slice()),
            ("png.bin", b"\x89PNG\r\n\x1A\n".as_slice()),
            ("webp.bin", b"RIFF\x04\0\0\0WEBP".as_slice()),
        ] {
            let cover = fixture.file(name, bytes);
            assert!(build_ffmpeg_tag_args(
                Path::new("song.flac"),
                Path::new("out.flac"),
                "",
                "",
                "",
                Some(&cover)
            )
            .is_ok());
        }
    }

    #[test]
    fn unsupported_extensions_are_rejected_before_spawning_ffmpeg() {
        let fixture = Fixture::new();
        for ext in ["wav", "aac", "txt"] {
            let input = fixture.file(&format!("song.{ext}"), b"original audio");
            assert!(build_ffmpeg_tag_args(
                &input,
                &temp_tag_path(&input, 0).unwrap(),
                "",
                "",
                "",
                None
            )
            .unwrap_err()
            .contains("Unsupported audio extension"));
            assert!(write_local_metadata_with_bin(
                "flyplayer-missing-ffmpeg",
                &input,
                "",
                "",
                "",
                None
            )
            .unwrap_err()
            .contains("Unsupported audio extension"));
            assert_eq!(fs::read(&input).unwrap(), b"original audio");
        }
    }

    #[test]
    fn editable_tags_reuse_the_header_scan_and_preserve_absent_fields() {
        let fixture = Fixture::new();
        let mut bytes = b"ID3\x03\0\0\0\0\0\0".to_vec();
        for (id, payload) in [
            (b"TIT2", b"\x03Title".as_slice()),
            (b"TPE1", b"\x03Artist".as_slice()),
            (b"TALB", b"\x03Album".as_slice()),
            (b"APIC", b"".as_slice()),
        ] {
            bytes.extend_from_slice(id);
            bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            bytes.extend_from_slice(&[0; 2]);
            bytes.extend_from_slice(payload);
        }
        bytes[9] = (bytes.len() - 10) as u8;
        let input = fixture.file("song.mp3", &bytes);
        assert_eq!(
            read_editable_tags(&input),
            EditableTags {
                title: "Title".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                has_cover: true,
            }
        );
        for ext in ["mp3", "flac", "m4a", "mp4", "ogg", "opus"] {
            let input = fixture.file(&format!("untagged.{ext}"), b"unrecognized header");
            assert_eq!(read_editable_tags(&input), EditableTags::default());
        }
        assert_eq!(
            read_editable_tags(&fixture.0.join("missing.mp3")),
            EditableTags::default()
        );
    }

    #[test]
    fn missing_binary_cleans_temp_and_preserves_original() {
        let fixture = Fixture::new();
        let input = fixture.file("song.mp3", b"original audio");
        let tmp = temp_tag_path(&input, 0).unwrap();
        fs::write(&tmp, b"stale output").unwrap();
        let missing_bin = fixture.0.join("missing-ffmpeg");
        let error = write_local_metadata_with_bin(
            missing_bin.to_str().unwrap(),
            &input,
            "Title",
            "Artist",
            "Album",
            None,
        )
        .unwrap_err();
        assert!(error.contains("ffmpeg not found"), "{error}");
        assert!(error.contains("Install ffmpeg"));
        assert_eq!(fs::read(&tmp).unwrap(), b"stale output");
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 2);
        assert_eq!(fs::read(&input).unwrap(), b"original audio");
    }

    #[test]
    fn missing_and_nonfile_inputs_are_rejected() {
        let fixture = Fixture::new();
        let directory = fixture.0.join("directory.mp3");
        fs::create_dir(&directory).unwrap();
        for input in [fixture.0.join("missing.mp3"), directory] {
            let error =
                write_local_metadata_with_bin("flyplayer-missing-ffmpeg", &input, "", "", "", None)
                    .unwrap_err();
            assert!(
                error.contains("missing or is not a regular file"),
                "{error}"
            );
        }
        // Exercise the default entry point without relying on an installed ffmpeg.
        assert!(write_local_metadata(&fixture.0.join("missing.mp3"), "", "", "", None).is_err());
    }

    #[cfg(unix)]
    fn fake_ffmpeg(fixture: &Fixture, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = format!("#!/bin/sh\nfor output in \"$@\"; do :; done\n{body}\n");
        let path = fixture.file("fake ffmpeg", script.as_bytes());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    #[cfg(unix)]
    fn successful_write_replaces_original_and_removes_temp() {
        let fixture = Fixture::new();
        let input = fixture.file("song.mp3", b"original audio");
        let bin = fake_ffmpeg(&fixture, "printf 'updated audio' > \"$output\"");
        write_local_metadata_with_bin(
            bin.to_str().unwrap(),
            &input,
            "Title",
            "Artist",
            "Album",
            None,
        )
        .unwrap();
        assert_eq!(fs::read(&input).unwrap(), b"updated audio");
        fixture.assert_no_temp();
    }

    #[test]
    #[cfg(unix)]
    fn failed_or_empty_ffmpeg_output_never_replaces_original() {
        for body in [
            "printf partial > \"$output\"; printf 'bad audio' >&2; exit 1",
            "exit 0",
            ": > \"$output\"",
        ] {
            let fixture = Fixture::new();
            let input = fixture.file("song.flac", b"original audio");
            let tmp = temp_tag_path(&input, 0).unwrap();
            // A successful child that writes nothing must not promote stale output.
            fs::write(&tmp, b"stale output").unwrap();
            let bin = fake_ffmpeg(&fixture, body);
            let error =
                write_local_metadata_with_bin(bin.to_str().unwrap(), &input, "", "", "", None)
                    .unwrap_err();
            assert!(error.contains("ffmpeg"), "{error}");
            assert_eq!(fs::read(&tmp).unwrap(), b"stale output");
            assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 3);
            assert_eq!(fs::read(&input).unwrap(), b"original audio");
        }
    }

    #[test]
    #[cfg(unix)]
    fn ffmpeg_permission_and_sharing_errors_report_playback_lock() {
        for message in [
            "Permission denied",
            "Sharing violation",
            "File is being used by another process",
        ] {
            let fixture = Fixture::new();
            let input = fixture.file("song.m4a", b"original audio");
            let bin = fake_ffmpeg(
                &fixture,
                &format!("printf partial > \"$output\"; printf '{message}' >&2; exit 1"),
            );
            let error =
                write_local_metadata_with_bin(bin.to_str().unwrap(), &input, "", "", "", None)
                    .unwrap_err();
            assert_eq!(error, LOCKED_FILE_ERROR);
            fixture.assert_no_temp();
            assert_eq!(fs::read(&input).unwrap(), b"original audio");
        }
    }

    #[test]
    #[cfg(unix)]
    fn write_probe_rejects_permission_errors_before_spawning() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new();
        let input = fixture.file("song.mp3", b"original audio");
        fs::set_permissions(&input, fs::Permissions::from_mode(0o444)).unwrap();
        if OpenOptions::new().write(true).open(&input).is_ok() {
            return; // Root can write read-only files, so no permission error to test.
        }
        let error =
            write_local_metadata_with_bin("flyplayer-missing-ffmpeg", &input, "", "", "", None)
                .unwrap_err();
        assert_eq!(error, LOCKED_FILE_ERROR);
        assert_eq!(fs::read(&input).unwrap(), b"original audio");
    }

    #[test]
    #[cfg(unix)]
    fn rename_failure_cleans_temp_and_reports_the_problem() {
        let fixture = Fixture::new();
        let input = fixture.file("song.mp4", b"original audio");
        let bin = fake_ffmpeg(
            &fixture,
            r#"
            input=$5
            mv "$input" "$input.backup"
            mkdir "$input"
            printf updated > "$output"
        "#,
        );
        let error = write_local_metadata_with_bin(bin.to_str().unwrap(), &input, "", "", "", None)
            .unwrap_err();
        assert!(error.contains("Cannot replace audio file"), "{error}");
        fixture.assert_no_temp();
        assert_eq!(
            fs::read(fixture.0.join("song.mp4.backup")).unwrap(),
            b"original audio"
        );
    }
}
