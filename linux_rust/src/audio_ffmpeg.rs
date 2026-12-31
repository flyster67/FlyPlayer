//! FFmpeg decoding to interleaved stereo, little-endian f32 PCM.

use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::types::hide_window;

pub const FFMPEG_SAMPLE_RATE: u32 = 48_000;
pub const FFMPEG_CHANNELS: u32 = 2;
pub const READY_PREBUFFER_BYTES: usize = 12 * 1024;

const FRAME_BYTES: usize = FFMPEG_CHANNELS as usize * std::mem::size_of::<f32>();
const STDOUT_CAP: usize = 64 * 1024;
const STDERR_CAP: usize = 16 * 1024;
const BACKPRESSURE_DELAY: Duration = Duration::from_millis(5);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamHeaders {
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    pub container_fmt: Option<String>,
    pub loudness_norm: bool,
    pub is_live: bool,
}

fn sanitize_container_fmt(fmt: &str) -> Option<&str> {
    if fmt.bytes().any(|b| b == b'\r' || b == b'\n') {
        return None;
    }
    let trimmed = fmt.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        .then_some(trimmed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamError {
    HttpForbidden(String),
    Ytdlp(String),
    NoAudioStream,
    Other(String),
}

impl StreamError {
    pub fn message(&self) -> String {
        match self {
            Self::NoAudioStream => "No audio stream in file".into(),
            Self::HttpForbidden(message) | Self::Ytdlp(message) | Self::Other(message) => {
                message.clone()
            }
        }
    }

    pub fn is_http_forbidden(&self) -> bool {
        matches!(self, Self::HttpForbidden(_))
    }
}

pub fn is_http_url(input: &str) -> bool {
    input.trim().split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn extension(input: &str) -> Option<&str> {
    input
        .split(['?', '#'])
        .next()?
        .rsplit(['/', '\\'])
        .next()?
        .rsplit_once('.')
        .map(|(_, ext)| ext)
}

pub fn is_native_miniaudio_ext(path_or_url: &str) -> bool {
    !is_http_url(path_or_url)
        && extension(path_or_url).is_some_and(|ext| {
            ["mp3", "flac", "wav"]
                .iter()
                .any(|native| ext.eq_ignore_ascii_case(native))
        })
}

fn host_matches(host: &str, domain: &str) -> bool {
    host.eq_ignore_ascii_case(domain)
        || host
            .get(..host.len().saturating_sub(domain.len()))
            .is_some_and(|prefix| {
                prefix.ends_with('.') && host[prefix.len()..].eq_ignore_ascii_case(domain)
            })
}

pub fn needs_ytdlp_resolve(url: &str) -> bool {
    if !is_http_url(url) {
        return false;
    }
    let Some((_, rest)) = url.trim().split_once("://") else {
        return false;
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .trim_end_matches('.');

    if ["googlevideo.com", "sndcdn.com"]
        .iter()
        .any(|domain| host_matches(host, domain))
    {
        return false;
    }
    if extension(&rest[authority_end..]).is_some_and(|ext| {
        [
            "mp3", "flac", "wav", "m4a", "aac", "ogg", "oga", "opus", "mp4", "webm", "mkv", "mka",
            "mov", "m4v", "avi", "wma", "aif", "aiff", "alac", "ts", "m3u8", "mpd",
        ]
        .iter()
        .any(|media| ext.eq_ignore_ascii_case(media))
    }) {
        return false;
    }
    [
        "youtube.com",
        "youtu.be",
        "soundcloud.com",
        "tiktok.com",
        "vimeo.com",
        "twitch.tv",
        "bandcamp.com",
    ]
    .iter()
    .any(|domain| host_matches(host, domain))
}

fn resolve_bin(name: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let bundled = dir.join(format!("{name}.exe"));
            if bundled.is_file() {
                return bundled;
            }
        }
    }
    PathBuf::from(name)
}

pub fn resolve_ffmpeg_bin() -> PathBuf {
    resolve_bin("ffmpeg")
}

pub fn resolve_ffprobe_bin() -> PathBuf {
    resolve_bin("ffprobe")
}

fn seek_timestamp(seconds: f64) -> String {
    if (seconds * 1000.0).fract() == 0.0 {
        format!("{seconds:.3}")
    } else {
        format!("{seconds:.6}")
    }
}

#[allow(dead_code)]
pub fn build_ffmpeg_args(input: &str, start_sec: f64) -> Vec<String> {
    build_ffmpeg_args_with_headers(input, start_sec, None)
}

pub fn build_ffmpeg_args_with_headers(
    input: &str,
    start_sec: f64,
    headers: Option<&StreamHeaders>,
) -> Vec<String> {
    let mut args: Vec<String> = ["-nostdin", "-hide_banner", "-loglevel", "error"]
        .into_iter()
        .map(String::from)
        .collect();
    let mut container_fmt = None;
    if is_http_url(input) {
        let live = headers.is_some_and(|h| h.is_live);
        if live {
            args.extend(["-reconnect_at_eof".into(), "1".into()]);
        }
        args.extend(
            [
                "-probesize",
                "16384",
                "-analyzeduration",
                "100000",
                "-fflags",
                if live { "+nobuffer+discardcorrupt" } else { "+discardcorrupt" },
                "-reconnect",
                "1",
                "-reconnect_streamed",
                "1",
                "-reconnect_delay_max",
                "2",
                "-rw_timeout",
                "10000000",
            ]
            .into_iter()
            .map(String::from),
        );
        if let Some(headers) = headers {
            if let Some(user_agent) = &headers.user_agent {
                let user_agent = user_agent.trim().replace(['\r', '\n'], "");
                if !user_agent.is_empty() {
                    args.extend(["-user_agent".into(), user_agent]);
                }
            }
            if let Some(referer) = &headers.referer {
                let referer = referer.trim().replace(['\r', '\n'], "");
                if !referer.is_empty() {
                    args.extend(["-headers".into(), format!("Referer: {referer}\r\n")]);
                }
            }
            if let Some(fmt) = headers.container_fmt.as_deref().and_then(sanitize_container_fmt) {
                container_fmt = Some(fmt);
            }
        }
    }
    if start_sec > 0.0 {
        args.extend(["-ss".into(), seek_timestamp(start_sec)]);
    }
    if let Some(fmt) = container_fmt {
        args.extend(["-f".into(), fmt.into()]);
    }
    args.extend(["-i".into(), input.into()]);
    append_pcm_output(&mut args, headers.is_some_and(|h| h.loudness_norm));
    args
}

fn append_pcm_output(args: &mut Vec<String>, loudness_norm: bool) {
    args.extend(["-vn", "-sn", "-dn"].map(String::from));
    if loudness_norm {
        args.extend(["-af".into(), "dynaudnorm=f=150:g=15".into()]);
    }
    args.extend([
        "-f".into(),
        "f32le".into(),
        "-ac".into(),
        FFMPEG_CHANNELS.to_string(),
        "-ar".into(),
        FFMPEG_SAMPLE_RATE.to_string(),
        "pipe:1".into(),
    ]);
}

fn build_ytdlp_pipe_args(
    webpage_url: &str, generic: bool, seeking: bool, temp_dir: &std::path::Path,
) -> Vec<String> {
    let mut args = vec![
        "--no-config",
        "--no-cache-dir",
        "--quiet",
        "--no-warnings",
    ];
    if seeking {
        args.extend(["--progress", "--newline", "--progress-template",
            "download:fp:%(progress.downloaded_bytes)s"]);
    } else {
        args.push("--no-progress");
    }
    args.extend(["--no-playlist", "--hls-use-mpegts"]);
    if generic {
        args.extend([
            "--extractor-args",
            "youtube:player_client=default,visionos,android_vr",
            "-f",
            "bestaudio/best",
        ]);
    } else {
        args.extend([
            "-f",
            "bestaudio[ext=webm]/bestaudio[protocol^=http][protocol!*=m3u8]/bestaudio/best",
        ]);
    }
    let temp = format!("temp:{}", temp_dir.display());
    args.extend(["--no-part", "-P", &temp, "-o", "-", webpage_url]);
    args.into_iter().map(String::from).collect()
}

#[allow(dead_code)]
pub fn build_piped_ffmpeg_args(start_sec: f64) -> Vec<String> {
    build_piped_ffmpeg_args_with_loudness(start_sec, false)
}

pub fn build_piped_ffmpeg_args_with_loudness(start_sec: f64, loudness_norm: bool) -> Vec<String> {
    let mut args: Vec<String> = [
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        "pipe:0",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if start_sec > 0.0 {
        args.extend(["-ss".into(), seek_timestamp(start_sec)]);
    }
    append_pcm_output(&mut args, loudness_norm);
    args
}

#[allow(dead_code)]
pub fn classify_ffmpeg_error(stderr: &str, pcm_bytes_read: u64, exit_code: Option<i32>) -> String {
    classify_stream_error(stderr, pcm_bytes_read, exit_code).message()
}

pub(crate) fn retryable_ytdlp_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    is_http_403(&lower) || lower.contains("requested format is not available")
}

fn is_http_403(lower: &str) -> bool {
    [
        "http 403",
        "403 forbidden",
        "server returned 403",
        "http error 403",
        "status code 403",
    ]
    .iter()
    .any(|message| lower.contains(message))
}

pub fn classify_stream_error(
    stderr: &str,
    pcm_bytes_read: u64,
    exit_code: Option<i32>,
) -> StreamError {
    let detail = stderr.trim();
    let lower = detail.to_ascii_lowercase();
    if is_http_403(&lower) || [
        "410 gone",
        "server returned 410",
        "http error 410",
        "401 unauthorized",
        "server returned 401",
        "http error 401",
    ]
    .iter()
    .any(|message| lower.contains(message))
    {
        return StreamError::HttpForbidden(format!("FFmpeg failed: {detail}"));
    }
    if [
        "does not contain any stream",
        "matches no streams",
        "no audio stream",
        "no audio track",
        "no streams to mux",
    ]
    .iter()
    .any(|message| lower.contains(message))
        || (pcm_bytes_read == 0 && detail.is_empty() && exit_code == Some(0))
    {
        return StreamError::NoAudioStream;
    }
    if !detail.is_empty() {
        return StreamError::Other(format!("FFmpeg failed: {detail}"));
    }
    StreamError::Other(match exit_code {
        Some(0) => String::new(),
        Some(code) => format!("FFmpeg exited with code {code}"),
        None => "FFmpeg terminated without an exit code".into(),
    })
}

pub fn parse_ffmpeg_duration_from_stderr(stderr: &str) -> Option<f64> {
    stderr.lines().find_map(|line| {
        let (_, rest) = line.split_once("Duration:")?;
        let timestamp = rest.split_ascii_whitespace().next()?.trim_end_matches(',');
        let mut parts = timestamp.split(':');
        let hours = parts.next()?.parse::<u64>().ok()?;
        let minutes = parts.next()?.parse::<u32>().ok()?;
        let seconds = parts.next()?.parse::<f64>().ok()?;
        if parts.next().is_some()
            || minutes >= 60
            || !seconds.is_finite()
            || !(0.0..60.0).contains(&seconds)
        {
            return None;
        }
        Some(hours as f64 * 3600.0 + f64::from(minutes) * 60.0 + seconds)
    })
}

pub(crate) fn probe_duration_cancellable(
    input: &str,
    active_pid: &Arc<Mutex<Option<u32>>>,
    generation: Option<(&AtomicU64, u64)>,
) -> Option<f64> {
    if is_http_url(input) {
        return None;
    }
    let mut probe = Command::new(resolve_ffprobe_bin());
    hide_window(&mut probe);
    probe
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            "-i",
            input,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Ok(output) = output_cancellable(&mut probe, active_pid, generation) {
        if output.status.success() {
            if let Ok(seconds) = String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<f64>()
            {
                if seconds.is_finite() && seconds >= 0.0 {
                    return Some(seconds);
                }
            }
        }
    }

    let mut ffmpeg = Command::new(resolve_ffmpeg_bin());
    hide_window(&mut ffmpeg);
    ffmpeg
        .args(["-nostdin", "-hide_banner", "-i", input])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let output = output_cancellable(&mut ffmpeg, active_pid, generation).ok()?;
    // With no output specified, ffmpeg exits unsuccessfully after printing metadata.
    parse_ffmpeg_duration_from_stderr(&String::from_utf8_lossy(&output.stderr))
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    crate::download::kill_pid(pid);
}

#[cfg(windows)]
fn kill_pid(pid: u32) {
    let mut command = Command::new("taskkill");
    hide_window(&mut command);
    let _ = command
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub(crate) fn kill_active_pid(active_pid: &Mutex<Option<u32>>) {
    let active = active_pid.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(pid) = *active {
        kill_pid(pid);
    }
}

// yt-dlp uses fixed fragment names for stdout. Keep concurrent pipes isolated,
// and remove leftovers only after the associated producer has been reaped.
struct FragmentDir(PathBuf);

impl FragmentDir {
    fn reserve() -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let builder = &mut std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        loop {
            let path = std::env::temp_dir().join(format!(
                "flyplayer-stream-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

impl Drop for FragmentDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Owns reaping even if thread creation fails or a consumer callback panics.
struct ChildGuard {
    child: Child,
    _fragments: Option<FragmentDir>,
    active_pid: Arc<Mutex<Option<u32>>>,
}

impl ChildGuard {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        // Reap and clear the PID under the same lock used by stop().
        let mut active = self
            .active_pid
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let status = self.child.try_wait()?;
        if status.is_some() && *active == Some(self.child.id()) {
            *active = None;
        }
        Ok(status)
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            thread::sleep(BACKPRESSURE_DELAY);
        }
    }

    fn producer_exit_code(&mut self, cancel: &AtomicBool) -> Option<i32> {
        // EOF can precede process exit. Don't hang if FFmpeg rejected a live stream.
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        while !cancel.load(Ordering::Acquire) {
            if let Some(status) = self.try_wait().ok()? {
                return status.code();
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            thread::sleep(BACKPRESSURE_DELAY);
        }
        None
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

/// Reads up to `cap` bytes into memory and drains the rest to EOF so the child
/// never blocks on a full pipe or dies from SIGPIPE.
pub(crate) fn read_capped_and_drain(mut reader: impl Read, cap: usize) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(kept),
            Ok(count) => {
                let take = count.min(cap.saturating_sub(kept.len()));
                if take > 0 {
                    kept.extend_from_slice(&buffer[..take]);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Registers and reaps under the cancellation lock, including the spawn race.
/// The owning worker must finish before reusing the PID slot for another job.
pub(crate) fn output_cancellable(
    command: &mut Command,
    active_pid: &Arc<Mutex<Option<u32>>>,
    generation: Option<(&AtomicU64, u64)>,
) -> io::Result<Output> {
    output_cancellable_capped(command, active_pid, generation, STDOUT_CAP, STDERR_CAP)
}

pub(crate) fn output_cancellable_capped(
    command: &mut Command,
    active_pid: &Arc<Mutex<Option<u32>>>,
    generation: Option<(&AtomicU64, u64)>,
    stdout_cap: usize,
    stderr_cap: usize,
) -> io::Result<Output> {
    let mut active = active_pid.lock().unwrap_or_else(|err| err.into_inner());
    if generation.is_some_and(|(current, expected)| current.load(Ordering::Acquire) != expected) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Audio load cancelled",
        ));
    }
    crate::download::own_process_group(command);
    let child = command.spawn()?;
    *active = Some(child.id());
    drop(active);
    let mut child = ChildGuard {
        _fragments: None,
        child,
        active_pid: Arc::clone(active_pid),
    };
    let stdout = child.child.stdout.take();
    let stderr = child.child.stderr.take();
    thread::scope(move |scope| {
        let stdout_reader = match stdout {
            Some(pipe) => match thread::Builder::new()
                .name("fp-process-output".into())
                .stack_size(128 * 1024)
                .spawn_scoped(scope, move || read_capped_and_drain(pipe, stdout_cap))
            {
                Ok(reader) => Some(reader),
                Err(err) => {
                    drop(child);
                    return Err(err);
                }
            },
            None => None,
        };
        let stderr_result = match stderr {
            Some(pipe) => read_capped_and_drain(pipe, stderr_cap),
            None => Ok(Vec::new()),
        };
        if stderr_result.is_err() {
            kill_active_pid(active_pid);
        }
        let status = child.wait();
        drop(child);
        let stdout = match stdout_reader {
            Some(reader) => reader
                .join()
                .map_err(|_| io::Error::other("Process stdout reader panicked"))??,
            None => Vec::new(),
        };
        Ok(Output {
            status: status?,
            stdout,
            stderr: stderr_result?,
        })
    })
}

fn drain_stderr(reader: impl Read) -> Result<String, String> {
    let kept = read_capped_and_drain(reader, STDERR_CAP)
        .map_err(|err| format!("Failed to read FFmpeg stderr: {err}"))?;
    Ok(String::from_utf8_lossy(&kept).trim().to_string())
}

fn drain_ytdlp_stderr(mut reader: impl Read, progress: Option<&AtomicU64>) -> io::Result<String> {
    // yt-dlp normally prints the actionable error last.
    let mut tail = std::collections::VecDeque::with_capacity(STDERR_CAP);
    let mut buf = [0; 4096];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        tail.drain(..(tail.len() + n).saturating_sub(STDERR_CAP));
        tail.extend(&buf[..n]);
        // A line can straddle reads. Only increasing byte counts are activity.
        if let Some(progress) = progress {
            let bytes = tail.make_contiguous();
            for line in bytes[bytes.len().saturating_sub(n + 32)..].split_inclusive(|&c| c == b'\n') {
                if let Some(count) = line.strip_suffix(b"\n").and_then(|l| l.strip_prefix(b"fp:"))
                    .and_then(|n| std::str::from_utf8(n).ok()?.trim().parse::<u64>().ok())
                {
                    progress.fetch_max(count, Ordering::Release);
                }
            }
        }
    }
    let text = String::from_utf8_lossy(tail.make_contiguous());
    let mut lines = text.lines().rev().map(str::trim);
    let detail = lines
        .clone()
        .find(|line| line.starts_with("ERROR:"))
        .or_else(|| lines.find(|line| !line.is_empty() && !line.starts_with("fp:")))
        .unwrap_or_default();
    Ok(detail.chars().take(400).collect())
}

fn read_pcm<R, FPush, FReady>(
    mut reader: R,
    cancel: &AtomicBool,
    mut push_pcm: FPush,
    on_ready: FReady,
) -> Result<u64, String>
where
    R: Read,
    FPush: FnMut(&[f32]) -> usize,
    FReady: FnOnce(),
{
    // Heap buffers leave room for callbacks on the 128 KiB reader stack.
    let mut bytes = vec![0; 16 * 1024 + FRAME_BYTES - 1];
    let mut samples = Vec::with_capacity(16 * 1024 / std::mem::size_of::<f32>());
    let mut carry_len = 0;
    let mut pcm_bytes_read = 0;
    let mut pushed_bytes = 0;
    let mut on_ready = Some(on_ready);
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(pcm_bytes_read);
        }
        let count = match reader.read(&mut bytes[carry_len..]) {
            Ok(0) if carry_len != 0 => {
                return Err("FFmpeg produced an incomplete stereo PCM frame".into());
            }
            Ok(0) => {
                if pushed_bytes > 0 {
                    if let Some(ready) = on_ready.take() {
                        ready();
                    }
                }
                return Ok(pcm_bytes_read);
            }
            Ok(count) => count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("Failed to read FFmpeg PCM: {err}")),
        };
        pcm_bytes_read += count as u64;
        if cancel.load(Ordering::Acquire) {
            return Ok(pcm_bytes_read);
        }
        let available = carry_len + count;
        let complete = available / FRAME_BYTES * FRAME_BYTES;
        samples.clear();
        samples.extend(
            bytes[..complete]
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        );
        if !samples.is_empty() {
            let mut offset = 0;
            while offset < samples.len() {
                if cancel.load(Ordering::Acquire) {
                    return Ok(pcm_bytes_read);
                }
                let offered = samples.len() - offset;
                let accepted = push_pcm(&samples[offset..]).min(offered);
                offset += accepted;
                pushed_bytes += accepted * std::mem::size_of::<f32>();
                if pushed_bytes >= READY_PREBUFFER_BYTES {
                    if let Some(ready) = on_ready.take() {
                        ready();
                    }
                }
                if accepted < offered {
                    thread::sleep(BACKPRESSURE_DELAY);
                }
            }
        }
        // Carry up to seven bytes into the next read, preserving stereo frames.
        bytes.copy_within(complete..available, 0);
        carry_len = available - complete;
    }
}

pub struct FfmpegPcmStream {
    cancel: Arc<AtomicBool>,
    active_pid: Arc<Mutex<Option<u32>>>,
    aux_pid: Arc<Mutex<Option<u32>>>,
    reader: Option<JoinHandle<()>>,
}

impl FfmpegPcmStream {
    pub fn spawn_with_headers<FPush, FReady, FEof, FErr>(
        input: String,
        start_sec: f64,
        headers: Option<StreamHeaders>,
        push_pcm: FPush,
        on_ready: FReady,
        on_eof: FEof,
        on_error: FErr,
    ) -> Result<Self, String>
    where
        FPush: FnMut(&[f32]) -> usize + Send + 'static,
        FReady: FnOnce() + Send + 'static,
        FEof: FnOnce() + Send + 'static,
        FErr: FnOnce(StreamError) + Send + 'static,
    {
        let bin = resolve_ffmpeg_bin();
        let mut command = Command::new(&bin);
        hide_window(&mut command);
        let child = command
            .args(build_ffmpeg_args_with_headers(
                &input,
                start_sec,
                headers.as_ref(),
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("Failed to start FFmpeg ('{}'): {err}", bin.display()))?;
        Self::spawn_reader(child, None, None, push_pcm, on_ready, on_eof, on_error)
    }

    #[allow(dead_code)]
    pub fn spawn_ytdlp_piped_ffmpeg<FPush, FReady, FEof, FErr>(
        webpage_url: String,
        start_sec: f64,
        push_pcm: FPush,
        on_ready: FReady,
        on_eof: FEof,
        on_error: FErr,
    ) -> Result<Self, String>
    where
        FPush: FnMut(&[f32]) -> usize + Send + 'static,
        FReady: FnOnce() + Send + 'static,
        FEof: FnOnce() + Send + 'static,
        FErr: FnOnce(StreamError) + Send + 'static,
    {
        Self::spawn_ytdlp_piped_ffmpeg_with_loudness(
            webpage_url,
            start_sec,
            false,
            false,
            None,
            push_pcm,
            on_ready,
            on_eof,
            on_error,
        )
    }

    pub fn spawn_ytdlp_piped_ffmpeg_with_loudness<FPush, FReady, FEof, FErr>(
        webpage_url: String,
        start_sec: f64,
        loudness_norm: bool,
        generic: bool,
        seek_progress: Option<Arc<AtomicU64>>,
        push_pcm: FPush,
        on_ready: FReady,
        on_eof: FEof,
        on_error: FErr,
    ) -> Result<Self, String>
    where
        FPush: FnMut(&[f32]) -> usize + Send + 'static,
        FReady: FnOnce() + Send + 'static,
        FEof: FnOnce() + Send + 'static,
        FErr: FnOnce(StreamError) + Send + 'static,
    {
        let fragments = FragmentDir::reserve()
            .map_err(|err| format!("Cannot create yt-dlp temporary directory: {err}"))?;
        let bin = resolve_bin("yt-dlp");
        let mut command = Command::new(&bin);
        hide_window(&mut command);
        crate::download::own_process_group(&mut command);
        let child = command
            // Some fragment downloaders ignore -P when the output is stdout.
            .current_dir(&fragments.0)
            .args(build_ytdlp_pipe_args(&webpage_url, generic, seek_progress.is_some(), &fragments.0))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("Failed to start yt-dlp ('{}'): {err}", bin.display()))?;
        let mut aux_child = ChildGuard {
            _fragments: Some(fragments),
            active_pid: Arc::new(Mutex::new(Some(child.id()))),
            child,
        };
        let ytdlp_stdout = aux_child
            .child
            .stdout
            .take()
            .ok_or_else(|| "yt-dlp stdout pipe unavailable".to_string())?;
        let bin = resolve_ffmpeg_bin();
        let child = {
            let mut command = Command::new(&bin);
            hide_window(&mut command);
            command
                .args(build_piped_ffmpeg_args_with_loudness(
                    start_sec,
                    loudness_norm,
                ))
                .stdin(Stdio::from(ytdlp_stdout))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|err| format!("Failed to start FFmpeg ('{}'): {err}", bin.display()))?
        }; // Drop the parent's copy of the input pipe immediately after spawning.
        Self::spawn_reader(child, Some(aux_child), seek_progress, push_pcm, on_ready, on_eof, on_error)
    }

    fn spawn_reader<FPush, FReady, FEof, FErr>(
        child: Child,
        mut aux_child: Option<ChildGuard>,
        seek_progress: Option<Arc<AtomicU64>>,
        push_pcm: FPush,
        on_ready: FReady,
        on_eof: FEof,
        on_error: FErr,
    ) -> Result<Self, String>
    where
        FPush: FnMut(&[f32]) -> usize + Send + 'static,
        FReady: FnOnce() + Send + 'static,
        FEof: FnOnce() + Send + 'static,
        FErr: FnOnce(StreamError) + Send + 'static,
    {
        let active_pid = Arc::new(Mutex::new(Some(child.id())));
        let aux_pid = aux_child
            .as_ref()
            .map(|child| Arc::clone(&child.active_pid))
            .unwrap_or_else(|| Arc::new(Mutex::new(None)));
        let mut child = ChildGuard {
            _fragments: None,
            child,
            active_pid: Arc::clone(&active_pid),
        };
        let stdout = child
            .child
            .stdout
            .take()
            .ok_or_else(|| "FFmpeg stdout pipe unavailable".to_string())?;
        let stderr = child
            .child
            .stderr
            .take()
            .ok_or_else(|| "FFmpeg stderr pipe unavailable".to_string())?;
        let producer_reader = aux_child
            .as_mut()
            .and_then(|aux| aux.child.stderr.take())
            .map(|pipe| {
                thread::Builder::new()
                    .name("fp-ytdlp-stderr".into())
                    .stack_size(128 * 1024)
                    .spawn(move || drain_ytdlp_stderr(pipe, seek_progress.as_deref()))
            })
            .transpose()
            .map_err(|err| format!("Failed to start yt-dlp stderr reader: {err}"))?;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_ref = Arc::clone(&cancel);
        let pid_ref = Arc::clone(&active_pid);
        let aux_pid_ref = Arc::clone(&aux_pid);
        let reader = thread::Builder::new()
            .name("fp-ffmpeg".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let stderr_reader = match thread::Builder::new()
                    .name("fp-ffmpeg-stderr".into())
                    .stack_size(128 * 1024)
                    .spawn(move || drain_stderr(stderr))
                {
                    Ok(reader) => reader,
                    Err(err) => {
                        drop(child);
                        drop(aux_child);
                        if !cancel_ref.load(Ordering::Acquire) {
                            on_error(StreamError::Other(format!(
                                "Failed to start FFmpeg stderr reader: {err}"
                            )));
                        }
                        return;
                    }
                };
                let pcm = read_pcm(stdout, &cancel_ref, push_pcm, on_ready);
                if pcm.is_err() || cancel_ref.load(Ordering::Acquire) {
                    kill_active_pid(&aux_pid_ref);
                    kill_active_pid(&pid_ref);
                }
                let status = child.wait();
                drop(child);
                let producer_code =
                    if matches!(pcm, Ok(0)) {
                        aux_child
                            .as_mut()
                            .and_then(|aux| aux.producer_exit_code(&cancel_ref))
                    } else {
                        None
                    };
                drop(aux_child);
                let producer_error = producer_reader
                    .and_then(|reader| reader.join().ok()?.ok())
                    .unwrap_or_default();
                let stderr = stderr_reader
                    .join()
                    .map_err(|_| "FFmpeg stderr reader panicked".to_string())
                    .and_then(|result| result);
                if cancel_ref.load(Ordering::Acquire) {
                    return;
                }
                if retryable_ytdlp_error(&producer_error) {
                    on_error(StreamError::Ytdlp(format!(
                        "yt-dlp failed: {producer_error}"
                    )));
                    return;
                }
                if let Some(code) = producer_code.filter(|code| *code != 0) {
                    let message = if producer_error.is_empty() {
                        format!("yt-dlp exited with code {code}")
                    } else {
                        format!("yt-dlp failed: {producer_error}")
                    };
                    on_error(StreamError::Ytdlp(message));
                    return;
                }
                match (pcm, status, stderr) {
                    (Err(err), _, _) => on_error(StreamError::Other(err)),
                    (_, Err(err), _) => on_error(StreamError::Other(format!(
                        "Failed to wait for FFmpeg: {err}"
                    ))),
                    (_, _, Err(err)) => on_error(StreamError::Other(err)),
                    (Ok(count), Ok(status), Ok(stderr)) => {
                        if status.success() && count > 0 {
                            on_eof();
                        } else {
                            on_error(classify_stream_error(&stderr, count, status.code()));
                        }
                    }
                }
            })
            .map_err(|err| format!("Failed to start FFmpeg reader: {err}"))?;
        Ok(Self {
            cancel,
            active_pid,
            aux_pid,
            reader: Some(reader),
        })
    }

    pub fn stop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        kill_active_pid(&self.aux_pid);
        kill_active_pid(&self.active_pid);
        if let Some(reader) = self.reader.take() {
            // A callback may drop its own stream; a thread cannot join itself.
            if reader.thread().id() != thread::current().id() {
                let _ = reader.join();
            }
        }
    }
}

impl Drop for FfmpegPcmStream {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Cursor;

    #[test]
    fn cancelled_generation_never_launches_a_process() {
        let active_pid = Arc::new(Mutex::new(None));
        let generation = AtomicU64::new(2);
        let mut command = Command::new("flyplayer-process-must-not-be-launched");
        hide_window(&mut command);
        let error =
            output_cancellable(&mut command, &active_pid, Some((&generation, 1))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(active_pid.lock().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn cancellable_output_drains_both_pipes_and_clears_the_pid() {
        let active_pid = Arc::new(Mutex::new(None));
        let mut command = Command::new("sh");
        hide_window(&mut command);
        command
            .args(["-c", "printf stdout; printf stderr >&2"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = output_cancellable(&mut command, &active_pid, None).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"stdout");
        assert_eq!(output.stderr, b"stderr");
        assert!(active_pid.lock().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_kills_and_reaps_an_in_flight_process() {
        let active_pid = Arc::new(Mutex::new(None));
        let worker_pid = Arc::clone(&active_pid);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let mut command = Command::new("cat");
            hide_window(&mut command);
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = tx.send(output_cancellable(&mut command, &worker_pid, None));
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while active_pid.lock().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "Process did not start"
            );
            thread::yield_now();
        }
        kill_active_pid(&active_pid);
        let output = rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        worker.join().unwrap();
        assert!(!output.status.success());
        assert!(active_pid.lock().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn piped_stream_stop_and_drop_kill_and_reap_both_processes() {
        for stop_explicitly in [true, false] {
            let mut command = Command::new("cat");
            hide_window(&mut command);
            crate::download::own_process_group(&mut command);
            let child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut aux_child = ChildGuard {
                _fragments: None,
                active_pid: Arc::new(Mutex::new(Some(child.id()))),
                child,
            };
            // Keep the producer waiting for input until cancellation kills it.
            let _stdin = aux_child.child.stdin.take().unwrap();
            let stdout = aux_child.child.stdout.take().unwrap();
            let child = {
                let mut command = Command::new("cat");
                hide_window(&mut command);
                command
                    .stdin(Stdio::from(stdout))
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            };
            let callbacks = Arc::new(AtomicU64::new(0));
            let eof_callbacks = Arc::clone(&callbacks);
            let error_callbacks = Arc::clone(&callbacks);
            let mut stream = FfmpegPcmStream::spawn_reader(
                child,
                Some(aux_child),
                None,
                |samples| samples.len(),
                || panic!("An empty pipe must not announce readiness"),
                move || {
                    eof_callbacks.fetch_add(1, Ordering::Relaxed);
                },
                move |_| {
                    error_callbacks.fetch_add(1, Ordering::Relaxed);
                },
            )
            .unwrap();
            let active_pid = Arc::clone(&stream.active_pid);
            let aux_pid = Arc::clone(&stream.aux_pid);
            let pids = [
                active_pid.lock().unwrap().unwrap(),
                aux_pid.lock().unwrap().unwrap(),
            ];
            assert_eq!(unsafe { libc::getpgid(pids[1] as _) }, pids[1] as i32);
            if stop_explicitly {
                stream.stop();
            }
            drop(stream);
            assert!(active_pid.lock().unwrap().is_none());
            assert!(aux_pid.lock().unwrap().is_none());
            assert_eq!(callbacks.load(Ordering::Relaxed), 0);
            for pid in pids {
                assert_eq!(
                    unsafe {
                        libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG)
                    },
                    -1
                );
                assert_eq!(
                    io::Error::last_os_error().raw_os_error(),
                    Some(libc::ECHILD)
                );
            }
        }
    }

    #[test]
    fn probe_duration_skips_http_urls_before_process_management() {
        let active_pid = Arc::new(Mutex::new(None));
        let generation = AtomicU64::new(2);
        let active = active_pid.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                let result = ["http://example.test/a", "https://a", " HTTPS://a "].map(|input| {
                    probe_duration_cancellable(input, &active_pid, Some((&generation, 1)))
                });
                let _ = tx.send(result);
            });
            // A cancelled generation prevents a regressed probe from spawning once unlocked.
            let result = rx.recv_timeout(Duration::from_secs(2));
            drop(active);
            assert_eq!(result.unwrap(), [None; 3]);
        });
    }

    #[test]
    fn http_schemes_are_case_insensitive_and_exact() {
        for input in [
            "http://example.test/a",
            "https://a",
            "HTTPS://a",
            " http://a ",
        ] {
            assert!(is_http_url(input), "{input}");
        }
        for input in ["", "https:/a", "httpsx://a", "ftp://a", "a.mp3", "שיר.mp3"] {
            assert!(!is_http_url(input), "{input}");
        }
    }

    #[test]
    fn local_args_select_stereo_f32_without_reconnect() {
        assert_eq!(
            build_ffmpeg_args("/music/Some Song.mp4", 0.0),
            [
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                "/music/Some Song.mp4",
                "-vn",
                "-sn",
                "-dn",
                "-f",
                "f32le",
                "-ac",
                "2",
                "-ar",
                "48000",
                "pipe:1",
            ]
        );
    }

    #[test]
    fn seek_progress_ignores_regressions_and_preserves_errors() {
        let bytes = AtomicU64::new(0);
        let mut data = vec![b' '; 4092];
        data.extend_from_slice(b"\nfp:12345\r\nfp:12\nfp:invalid\nERROR: forbidden\nfp:88\n");
        let error = drain_ytdlp_stderr(&data[..], Some(&bytes)).unwrap();
        assert_eq!(bytes.load(Ordering::Acquire), 12345);
        assert_eq!(error, "ERROR: forbidden");
    }

    #[test]
    fn network_options_are_http_input_only() {
        let flags = [
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_delay_max",
            "2",
            "-rw_timeout",
            "10000000",
        ];
        for url in ["http://cdn.test/a", "https://cdn.test/a"] {
            let args = build_ffmpeg_args(url, 42.5);
            assert!(!args.iter().any(|a| a == "-reconnect_at_eof" || a.contains("nobuffer")));
            let live = StreamHeaders { is_live: true, ..Default::default() };
            let args = build_ffmpeg_args_with_headers(url, 42.5, Some(&live));
            assert!(args.windows(2).any(|w| w == ["-reconnect_at_eof", "1"]));
            assert!(args.windows(2).any(|w| w == ["-fflags", "+nobuffer+discardcorrupt"]));
            let input = args.iter().position(|a| a == "-i").unwrap();
            assert!(args[..input].windows(flags.len()).any(|w| w == flags));
            assert!(args[..input].windows(2).any(|w| w == ["-ss", "42.500"]));
        }
        for args in [
            build_ffmpeg_args("/music/song.mp4", 42.5),
            build_piped_ffmpeg_args_with_loudness(42.5, true),
        ] {
            assert!(!args
                .iter()
                .any(|a| a.starts_with("-reconnect") || a == "-rw_timeout"));
        }
    }

    #[test]
    fn http_args_enable_reconnect_before_input() {
        assert_eq!(
            build_ffmpeg_args("HTTPS://cdn.test/song?a=1&b=2", 0.0),
            [
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-probesize",
                "16384",
                "-analyzeduration",
                "100000",
                "-fflags",
                "+discardcorrupt",
                "-reconnect",
                "1",
                "-reconnect_streamed",
                "1",
                "-reconnect_delay_max",
                "2",
                "-rw_timeout",
                "10000000",
                "-i",
                "HTTPS://cdn.test/song?a=1&b=2",
                "-vn",
                "-sn",
                "-dn",
                "-f",
                "f32le",
                "-ac",
                "2",
                "-ar",
                "48000",
                "pipe:1",
            ]
        );
    }

    #[test]
    fn loudness_filter_is_optional_for_local_and_http_inputs() {
        for input in ["song.wav", "https://cdn.test/song"] {
            let mut headers = StreamHeaders::default();
            let args = build_ffmpeg_args_with_headers(input, 0.0, Some(&headers));
            assert_eq!(args, build_ffmpeg_args(input, 0.0));
            assert!(!args.iter().any(|arg| arg == "-af"));

            headers.loudness_norm = true;
            let args = build_ffmpeg_args_with_headers(input, 0.0, Some(&headers));
            assert!(args
                .windows(4)
                .any(|w| w == ["-af", "dynaudnorm=f=150:g=15", "-f", "f32le"]));
        }
    }

    #[test]
    fn loudness_filter_is_optional_for_piped_input() {
        let args = build_piped_ffmpeg_args_with_loudness(0.0, false);
        assert_eq!(args, build_piped_ffmpeg_args(0.0));
        assert!(!args.iter().any(|arg| arg == "-af"));
        let args = build_piped_ffmpeg_args_with_loudness(0.0, true);
        assert!(args
            .windows(4)
            .any(|w| w == ["-af", "dynaudnorm=f=150:g=15", "-f", "f32le"]));
    }

    #[test]
    fn http_headers_and_low_latency_options_precede_input() {
        let headers = StreamHeaders {
            user_agent: Some("FlyPlayer/1.0".into()),
            referer: Some("https://example.test/watch".into()),
            container_fmt: Some("matroska".into()),
            ..Default::default()
        };
        let input = "https://cdn.test/song";
        let args = build_ffmpeg_args_with_headers(input, 12.34567, Some(&headers));
        let input_index = args.iter().position(|arg| arg == "-i").unwrap();
        assert_eq!(
            &args[..input_index],
            [
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-probesize",
                "16384",
                "-analyzeduration",
                "100000",
                "-fflags",
                "+discardcorrupt",
                "-reconnect",
                "1",
                "-reconnect_streamed",
                "1",
                "-reconnect_delay_max",
                "2",
                "-rw_timeout",
                "10000000",
                "-user_agent",
                "FlyPlayer/1.0",
                "-headers",
                "Referer: https://example.test/watch\r\n",
                "-ss",
                "12.345670",
                "-f",
                "matroska",
            ]
        );
        assert_eq!(args[input_index + 1], input);
        assert_eq!(
            build_ffmpeg_args_with_headers("song.wav", 0.0, Some(&headers)),
            build_ffmpeg_args("song.wav", 0.0)
        );
    }

    #[test]
    fn http_headers_strip_crlf_and_omit_empty_values() {
        let input = "https://cdn.test/song";
        let headers = StreamHeaders {
            user_agent: Some(" \tFly\rPlayer\n/1.0\r\n ".into()),
            referer: Some(" \r\nhttps://example.test/\r\nwatch\n ".into()),
            container_fmt: Some(" mp4 ".into()),
            ..Default::default()
        };
        let args = build_ffmpeg_args_with_headers(input, 0.0, Some(&headers));
        let ua = args.iter().position(|arg| arg == "-user_agent").unwrap();
        let referer = args.iter().position(|arg| arg == "-headers").unwrap();
        let input_index = args.iter().position(|arg| arg == "-i").unwrap();
        assert_eq!(args[ua + 1], "FlyPlayer/1.0");
        assert_eq!(args[referer + 1], "Referer: https://example.test/watch\r\n");
        assert_eq!(&args[input_index - 2..input_index], ["-f", "mp4"]);
        for headers in [
            StreamHeaders::default(),
            StreamHeaders {
                user_agent: Some(" \r\n\t".into()),
                referer: Some("\n \r\n".into()),
                container_fmt: Some("   ".into()),
                ..Default::default()
            },
        ] {
            assert_eq!(
                build_ffmpeg_args_with_headers(input, 0.0, Some(&headers)),
                build_ffmpeg_args(input, 0.0)
            );
        }
    }

    #[test]
    fn ready_prebuffer_is_12kib_and_invalid_container_fmt_is_ignored() {
        assert_eq!(READY_PREBUFFER_BYTES, 12 * 1024);
        let input = "https://cdn.test/song";
        for bad in ["", "   ", "mp4;rm -rf", "matroska/evil", "ogg\n", "-f"] {
            let headers = StreamHeaders {
                container_fmt: Some(bad.into()),
                ..Default::default()
            };
            assert_eq!(
                build_ffmpeg_args_with_headers(input, 0.0, Some(&headers)),
                build_ffmpeg_args(input, 0.0),
                "invalid container_fmt should be ignored: {bad:?}"
            );
        }
        let valid = StreamHeaders {
            container_fmt: Some("ogg_opus-1".into()),
            ..Default::default()
        };
        let args = build_ffmpeg_args_with_headers(input, 0.0, Some(&valid));
        let input_index = args.iter().position(|arg| arg == "-i").unwrap();
        assert_eq!(&args[input_index - 2..input_index], ["-f", "ogg_opus-1"]);
    }

    #[test]
    fn fragments_are_isolated_and_cleaned_on_drop() {
        let dir = FragmentDir::reserve().unwrap();
        let other = FragmentDir::reserve().unwrap();
        let file = dir.0.join("--Frag18");
        std::fs::write(&file, b"fragment").unwrap();
        drop(dir);
        assert!(!file.exists());
        assert!(other.0.is_dir());
    }

    #[test]
    fn ytdlp_pipe_args_select_audio_and_stdout() {
        let dir = FragmentDir::reserve().unwrap();
        let url = "https://example.test/watch?v=123&list=456";
        assert_eq!(
            build_ytdlp_pipe_args(url, false, false, &dir.0),
            [
                "--no-config",
                "--no-cache-dir",
                "--quiet",
                "--no-warnings",
                "--no-progress",
                "--no-playlist",
                "--hls-use-mpegts",
                "-f",
                "bestaudio[ext=webm]/bestaudio[protocol^=http][protocol!*=m3u8]/bestaudio/best",
                "--no-part",
                "-P",
                &format!("temp:{}", dir.0.display()),
                "-o",
                "-",
                url,
            ]
        );
        let seeking = build_ytdlp_pipe_args(url, false, true, &dir.0);
        assert!(seeking.iter().any(|arg| arg == "download:fp:%(progress.downloaded_bytes)s"));
        assert!(!seeking.iter().any(|arg| arg == "--no-progress"));
        let mut expected = build_ytdlp_pipe_args(url, false, false, &dir.0);
        expected[8] = "bestaudio/best".into();
        expected.splice(
            7..7,
            [
                "--extractor-args".into(),
                "youtube:player_client=default,visionos,android_vr".into(),
            ],
        );
        assert_eq!(build_ytdlp_pipe_args(url, true, false, &dir.0), expected);
    }

    #[cfg(unix)]
    #[test]
    fn piped_failure_prefers_retryable_errors_or_nonzero_producer_before_pcm() {
        let format_error = "ERROR: Requested format is not available";
        let forbidden = "ERROR: unable to download video data: HTTP Error 403: Forbidden";
        for (exit, pcm, detail, producer_wins) in [
            (1, false, format_error, true),
            (0, false, format_error, true),
            (1, true, format_error, true),
            (1, false, forbidden, true),
            (1, true, forbidden, true),
            (1, true, "ERROR: missing video id abc403xyz", false),
        ] {
            let child = Command::new("sh")
                .args([
                    "-c",
                    "head -c 262144 /dev/zero >&2; echo >&2; \
                     echo \"$2\" >&2; echo hint >&2; exit $1",
                    "producer",
                    &exit.to_string(),
                    detail,
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut producer = ChildGuard {
                _fragments: None,
                active_pid: Arc::new(Mutex::new(Some(child.id()))),
                child,
            };
            let decoder = Command::new("sh")
                .args([
                    "-c",
                    "cat; printf '%s' \"$1\"; echo invalid >&2; exit 1",
                    "decoder",
                    if pcm { "12345678" } else { "" },
                ])
                .stdin(producer.child.stdout.take().unwrap())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let mut stream = FfmpegPcmStream::spawn_reader(
                decoder,
                Some(producer),
                None,
                |samples| samples.len(),
                || {},
                || panic!("decoder failed"),
                move |err| tx.send(err).unwrap(),
            )
            .unwrap();
            let error = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            stream.stop();
            assert!(stream.active_pid.lock().unwrap().is_none());
            assert!(stream.aux_pid.lock().unwrap().is_none());
            let expected = if producer_wins {
                StreamError::Ytdlp(format!("yt-dlp failed: {detail}"))
            } else {
                StreamError::Other("FFmpeg failed: invalid".into())
            };
            assert_eq!(error, expected);
        }
    }

    #[test]
    fn seeks_preserve_submillisecond_positions() {
        for args in [build_ffmpeg_args("test.ogg", 0.000125), build_piped_ffmpeg_args(0.000125)] {
            assert!(args.windows(2).any(|pair| pair == ["-ss", "0.000125"]));
        }
    }

    #[test]
    fn piped_ffmpeg_args_seek_after_pipe_input() {
        assert_eq!(
            build_piped_ffmpeg_args(12.34567),
            [
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                "pipe:0",
                "-ss",
                "12.345670",
                "-vn",
                "-sn",
                "-dn",
                "-f",
                "f32le",
                "-ac",
                "2",
                "-ar",
                "48000",
                "pipe:1",
            ]
        );
        for start in [0.0, -0.0, -1.0, f64::NAN] {
            let args = build_piped_ffmpeg_args(start);
            assert!(!args.iter().any(|arg| arg == "-ss"));
            let input_index = args.iter().position(|arg| arg == "-i").unwrap();
            assert_eq!(&args[input_index..input_index + 3], ["-i", "pipe:0", "-vn"]);
        }
    }

    #[test]
    fn seek_is_formatted_to_microseconds_before_input() {
        for input in ["song.wav", "http://cdn.test/song"] {
            let args = build_ffmpeg_args(input, 12.34567);
            let seek = args.iter().position(|arg| arg == "-ss").unwrap();
            assert_eq!(&args[seek..seek + 4], ["-ss", "12.345670", "-i", input]);
        }
        for start in [0.0, -0.0, -1.0, f64::NAN] {
            assert!(!build_ffmpeg_args("song.wav", start)
                .iter()
                .any(|a| a == "-ss"));
        }
    }

    #[test]
    fn native_extensions_are_local_and_case_insensitive() {
        for input in [
            "song.mp3",
            "song.FLAC",
            "Song.WaV",
            "/music/a song.mp3",
            "C:\\Music\\song.FLAC",
            "שיר.wav",
            "song.mp3?download=1#part",
        ] {
            assert!(is_native_miniaudio_ext(input), "{input}");
        }
        for input in [
            "",
            "song",
            "song.mp4",
            "song.m4a",
            "song.ogg",
            "song.mp3.bak",
            "/music.mp3/song",
            "http://cdn.test/song.mp3",
            "HTTPS://cdn.test/song.FLAC",
        ] {
            assert!(!is_native_miniaudio_ext(input), "{input}");
        }
    }

    #[test]
    fn webpage_hosts_and_subdomains_need_resolution() {
        for url in [
            "https://youtube.com/watch?v=123",
            "https://www.youtube.com/watch?v=123",
            "https://music.youtube.com/watch?v=123",
            "https://youtu.be/123",
            "https://soundcloud.com/artist/song",
            "https://www.tiktok.com/@artist/video/123",
            "https://vm.tiktok.com/123/",
            "https://vimeo.com/123",
            "https://player.vimeo.com/video/123",
            "https://www.twitch.tv/artist",
            "https://artist.bandcamp.com/track/song",
            "HTTPS://MUSIC.YOUTUBE.COM:443/watch?v=123",
            "https://youtube.com./watch?v=123",
            "https://user:pass@youtube.com/watch?v=123",
            "https://youtube.com/watch?title=song.mp3",
        ] {
            assert!(needs_ytdlp_resolve(url), "{url}");
        }
    }

    #[test]
    fn direct_media_and_unrelated_hosts_do_not_need_resolution() {
        for url in [
            "https://googlevideo.com/videoplayback?id=123",
            "https://rr1.googlevideo.com/videoplayback?id=123",
            "https://cf-media.sndcdn.com/stream?token=123",
            "https://youtube.com/file.MP3?token=123#part",
            "https://soundcloud.com/file.m4a",
            "https://vimeo.com/video.mp4",
            "https://twitch.tv/live.m3u8?token=123",
            "https://youtube.com/stream.mpd",
            "https://youtube.com/file.webm",
            "https://youtube.com/file.FLAC",
            "https://youtube.com/file.wav",
            "https://youtube.com/file.opus",
            "https://youtube.com/file.ogg",
            "https://youtube.com/file.aac",
            "https://notyoutube.com/watch",
            "https://youtube.com.evil.test/watch",
            "https://youtube.com@evil.test/watch",
            "https://example.test/youtube.com/watch",
            "https://example.test/?url=https://youtube.com/watch",
            "https://例子.test/watch",
            "https://[::1]:8080/song",
            "ftp://youtube.com/watch",
            "/music/youtube.com/song.mp4",
            "",
        ] {
            assert!(!needs_ytdlp_resolve(url), "{url}");
        }
    }

    #[test]
    fn durations_parse_ffmpeg_metadata_and_long_recordings() {
        for (stderr, expected) in [
            (
                "  Duration: 00:00:00.00, start: 0.000000, bitrate: 128 kb/s",
                0.0,
            ),
            (
                "Input #0, mp3, from 'song':\n  Duration: 01:02:03.45, start: 0",
                3723.45,
            ),
            ("Duration: 123:45:06.125", 445506.125),
            ("Duration:\t00:00:01.5, bitrate: 128 kb/s\r\n", 1.5),
            (
                "Duration: N/A, start: 0\nDuration: 00:00:02.25, start: 0",
                2.25,
            ),
        ] {
            let actual = parse_ffmpeg_duration_from_stderr(stderr).unwrap();
            assert!((actual - expected).abs() < 1e-8, "{stderr}: {actual}");
        }
    }

    #[test]
    fn durations_reject_missing_invalid_and_nonfinite_values() {
        for stderr in [
            "",
            "Duration:",
            "Duration: N/A, start: 0",
            "00:00:01.00",
            "Duration: 00:01",
            "Duration: 00:00:01:02",
            "Duration: -01:00:00",
            "Duration: 00:60:00",
            "Duration: 00:00:60",
            "Duration: 00:00:-1",
            "Duration: 00:00:NaN",
            "Duration: 00:00:inf",
            "Duration: xx:00:00",
        ] {
            assert_eq!(parse_ffmpeg_duration_from_stderr(stderr), None, "{stderr}");
        }
    }

    #[test]
    fn streamless_errors_have_the_exact_audio_error() {
        for stderr in [
            "Output file #0 does not contain any stream",
            "Stream map '0:a' matches no streams.\nTo ignore this, add a trailing '?'.",
            "OUTPUT FILE DOES NOT CONTAIN ANY STREAM",
            "No audio streams found in movie.mp4",
            "No audio track in input",
            "No streams to mux were specified",
        ] {
            let error = classify_stream_error(stderr, 0, Some(1));
            assert_eq!(error, StreamError::NoAudioStream);
            assert!(!error.is_http_forbidden());
            assert_eq!(
                classify_ffmpeg_error(stderr, 0, Some(1)),
                "No audio stream in file"
            );
        }
        assert_eq!(
            classify_ffmpeg_error("", 0, Some(0)),
            "No audio stream in file"
        );
        assert_eq!(
            classify_stream_error("", 0, Some(0)),
            StreamError::NoAudioStream
        );
    }

    #[test]
    fn http_errors_are_forbidden_before_streamless_errors() {
        for stderr in [
            "403 Forbidden",
            "Server returned 403",
            "HTTP error 403",
            "Status code 403",
            "410 Gone",
            "SERVER RETURNED 410",
            "HTTP error 410",
            "401 Unauthorized",
            "Server returned 401",
            "HTTP ERROR 401",
        ] {
            let stderr = format!("  {stderr}\nNo audio stream found\n");
            let error = classify_stream_error(&stderr, 0, Some(1));
            let message = format!("FFmpeg failed: {}", stderr.trim());
            assert_eq!(error, StreamError::HttpForbidden(message.clone()));
            assert!(error.is_http_forbidden());
            assert_eq!(error.message(), message);
            assert_eq!(classify_ffmpeg_error(&stderr, 0, Some(1)), message);
        }
    }

    #[test]
    fn other_errors_preserve_diagnostics_and_exit_information() {
        for stderr in [
            "song.mp3: No such file or directory",
            "Server returned 403 Forbidden",
            "Invalid data found when processing input",
        ] {
            assert!(classify_ffmpeg_error(stderr, 0, Some(1)).contains(stderr));
        }
        let error = classify_stream_error("  Invalid data\n", 0, Some(1));
        assert_eq!(
            error,
            StreamError::Other("FFmpeg failed: Invalid data".into())
        );
        assert!(!error.is_http_forbidden());
        assert_eq!(error.message(), "FFmpeg failed: Invalid data");
        assert_eq!(classify_ffmpeg_error("", 8, Some(0)), "");
        assert_eq!(
            classify_ffmpeg_error("", 0, Some(7)),
            "FFmpeg exited with code 7"
        );
        assert_eq!(
            classify_ffmpeg_error("", 8, None),
            "FFmpeg terminated without an exit code"
        );
    }

    struct TinyReads<R>(R);

    impl<R: Read> Read for TinyReads<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let count = buf.len().min(3);
            self.0.read(&mut buf[..count])
        }
    }

    #[test]
    fn fragmented_frames_and_partial_pushes_preserve_every_sample() {
        let expected = [0.25_f32, -0.5, 1.0, -1.0, 0.125, 0.0];
        let bytes: Vec<u8> = expected
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut received = Vec::new();
        let ready = Cell::new(0);
        let mut calls = 0;
        let count = read_pcm(
            TinyReads(Cursor::new(bytes)),
            &AtomicBool::new(false),
            |samples| {
                assert_eq!(ready.get(), 0, "Short streams become ready at clean EOF");
                calls += 1;
                let accepted = if calls == 1 { 0 } else { samples.len().min(1) };
                received.extend_from_slice(&samples[..accepted]);
                accepted
            },
            || ready.set(ready.get() + 1),
        )
        .unwrap();
        assert_eq!(count, (expected.len() * 4) as u64);
        assert_eq!(received, expected);
        assert_eq!(ready.get(), 1);
    }

    #[test]
    fn readiness_waits_for_accepted_prebuffer_bytes() {
        let pushed_bytes = Cell::new(0);
        let ready = Cell::new(0);
        let mut calls = 0;
        let byte_count = READY_PREBUFFER_BYTES + FRAME_BYTES * 2;
        assert_eq!(
            read_pcm(
                Cursor::new(vec![0; byte_count]),
                &AtomicBool::new(false),
                |samples| {
                    assert_eq!(
                        ready.get(),
                        usize::from(pushed_bytes.get() >= READY_PREBUFFER_BYTES)
                    );
                    calls += 1;
                    let accepted = if calls == 1 {
                        0
                    } else {
                        samples.len().min(1024)
                    };
                    pushed_bytes.set(pushed_bytes.get() + accepted * std::mem::size_of::<f32>());
                    accepted
                },
                || {
                    assert_eq!(pushed_bytes.get(), READY_PREBUFFER_BYTES);
                    ready.set(ready.get() + 1);
                },
            )
            .unwrap(),
            byte_count as u64
        );
        assert_eq!(pushed_bytes.get(), byte_count);
        assert_eq!(ready.get(), 1);
    }

    #[test]
    fn empty_pcm_does_not_announce_ready() {
        assert_eq!(
            read_pcm(
                io::empty(),
                &AtomicBool::new(false),
                |_| panic!("Empty input must not offer samples"),
                || panic!("Empty input must not announce readiness"),
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn incomplete_frames_fail_without_announcing_ready() {
        for byte_count in [FRAME_BYTES - 1, FRAME_BYTES + 1, READY_PREBUFFER_BYTES - 1] {
            let ready = Cell::new(false);
            let result = read_pcm(
                Cursor::new(vec![0; byte_count]),
                &AtomicBool::new(false),
                |samples| samples.len(),
                || ready.set(true),
            );
            assert!(result.unwrap_err().contains("incomplete stereo PCM frame"));
            assert!(!ready.get());
        }
    }

    #[test]
    fn cancellation_interrupts_backpressure() {
        let cancel = AtomicBool::new(false);
        assert_eq!(
            read_pcm(
                Cursor::new(vec![0; FRAME_BYTES * 2]),
                &cancel,
                |_| {
                    cancel.store(true, Ordering::Release);
                    0
                },
                || {},
            )
            .unwrap(),
            (FRAME_BYTES * 2) as u64
        );
    }

    #[test]
    fn stderr_is_drained_completely_but_retained_with_a_cap() {
        let mut reader = Cursor::new(vec![b'x'; STDERR_CAP * 3]);
        let stderr = drain_stderr(&mut reader).unwrap();
        assert_eq!(stderr.len(), STDERR_CAP);
        assert_eq!(reader.position(), (STDERR_CAP * 3) as u64);
    }

    #[cfg(unix)]
    #[test]
    fn cancellable_output_caps_and_drains_large_stdout_and_stderr() {
        let active_pid = Arc::new(Mutex::new(None));
        let mut command = Command::new("sh");
        hide_window(&mut command);
        command
            .args([
                "-c",
                "head -c 262144 /dev/zero | tr '\\0' a; head -c 262144 /dev/zero | tr '\\0' b >&2",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output =
            output_cancellable_capped(&mut command, &active_pid, None, 1024, 512).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 1024);
        assert_eq!(output.stderr.len(), 512);
        assert!(output.stdout.iter().all(|&b| b == b'a'));
        assert!(output.stderr.iter().all(|&b| b == b'b'));
        assert!(active_pid.lock().unwrap().is_none());
    }
}
