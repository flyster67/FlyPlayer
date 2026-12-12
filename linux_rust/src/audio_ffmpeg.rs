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

const FRAME_BYTES: usize = FFMPEG_CHANNELS as usize * std::mem::size_of::<f32>();
const STDERR_CAP: usize = 16 * 1024;
const BACKPRESSURE_DELAY: Duration = Duration::from_millis(5);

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

pub fn build_ffmpeg_args(input: &str, start_sec: f64) -> Vec<String> {
    let mut args: Vec<String> = ["-nostdin", "-hide_banner", "-loglevel", "error"]
        .into_iter()
        .map(String::from)
        .collect();
    if is_http_url(input) {
        args.extend(
            [
                "-reconnect",
                "1",
                "-reconnect_streamed",
                "1",
                "-reconnect_delay_max",
                "5",
            ]
            .into_iter()
            .map(String::from),
        );
    }
    if start_sec > 0.0 {
        args.extend(["-ss".into(), format!("{start_sec:.3}")]);
    }
    args.extend(
        ["-i", input, "-vn", "-sn", "-dn", "-f", "f32le", "-ac"]
            .into_iter()
            .map(String::from),
    );
    args.extend([
        FFMPEG_CHANNELS.to_string(),
        "-ar".into(),
        FFMPEG_SAMPLE_RATE.to_string(),
        "pipe:1".into(),
    ]);
    args
}

pub fn classify_ffmpeg_error(stderr: &str, pcm_bytes_read: u64, exit_code: Option<i32>) -> String {
    let detail = stderr.trim();
    let lower = detail.to_ascii_lowercase();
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
        return "No audio stream in file".into();
    }
    if !detail.is_empty() {
        return format!("FFmpeg failed: {detail}");
    }
    match exit_code {
        Some(0) => String::new(),
        Some(code) => format!("FFmpeg exited with code {code}"),
        None => "FFmpeg terminated without an exit code".into(),
    }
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

#[allow(dead_code)]
pub fn probe_duration(input: &str) -> Option<f64> {
    probe_duration_cancellable(input, &Arc::new(Mutex::new(None)), None)
}

pub(crate) fn probe_duration_cancellable(
    input: &str,
    active_pid: &Arc<Mutex<Option<u32>>>,
    generation: Option<(&AtomicU64, u64)>,
) -> Option<f64> {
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
    // The PID remains protected by active_pid until the owning Child is reaped.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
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

/// Owns reaping even if thread creation fails or a consumer callback panics.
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
            // Reap and clear the PID under the same lock used by stop(), so a
            // recycled PID can never be killed. Never block stop() on wait().
            if self.child.try_wait()?.is_some() {
                if *active == Some(self.child.id()) {
                    *active = None;
                }
                return self.child.wait();
            }
            drop(active);
            thread::sleep(BACKPRESSURE_DELAY);
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let mut active = self
            .active_pid
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if *active == Some(self.child.id()) {
            *active = None;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Registers and reaps under the cancellation lock, including the spawn race.
/// The owning worker must finish before reusing the PID slot for another job.
pub(crate) fn output_cancellable(
    command: &mut Command,
    active_pid: &Arc<Mutex<Option<u32>>>,
    generation: Option<(&AtomicU64, u64)>,
) -> io::Result<Output> {
    let mut active = active_pid.lock().unwrap_or_else(|err| err.into_inner());
    if generation.is_some_and(|(current, expected)| current.load(Ordering::Acquire) != expected) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Audio load cancelled",
        ));
    }
    let child = command.spawn()?;
    *active = Some(child.id());
    drop(active);
    let mut child = ChildGuard {
        child,
        active_pid: Arc::clone(active_pid),
    };
    let stdout = child.child.stdout.take();
    let mut stderr = child.child.stderr.take();
    thread::scope(move |scope| {
        let stdout_reader = match thread::Builder::new()
            .name("fp-process-output".into())
            .stack_size(128 * 1024)
            .spawn_scoped(scope, move || {
                let mut bytes = Vec::new();
                if let Some(mut pipe) = stdout {
                    pipe.read_to_end(&mut bytes)?;
                }
                Ok::<_, io::Error>(bytes)
            }) {
            Ok(reader) => reader,
            Err(err) => {
                drop(child);
                return Err(err);
            }
        };
        let mut stderr_bytes = Vec::new();
        let stderr_result = match stderr.as_mut() {
            Some(pipe) => pipe.read_to_end(&mut stderr_bytes),
            None => Ok(0),
        };
        if stderr_result.is_err() {
            kill_active_pid(active_pid);
        }
        let status = child.wait();
        drop(child);
        let stdout = stdout_reader
            .join()
            .map_err(|_| io::Error::other("Process stdout reader panicked"))?;
        stderr_result?;
        Ok(Output {
            status: status?,
            stdout: stdout?,
            stderr: stderr_bytes,
        })
    })
}

fn drain_stderr(mut reader: impl Read) -> Result<String, String> {
    let mut kept = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                let count = count.min(STDERR_CAP.saturating_sub(kept.len()));
                kept.extend_from_slice(&buffer[..count]);
                // Continue draining after the cap so ffmpeg cannot block on stderr.
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("Failed to read FFmpeg stderr: {err}")),
        }
    }
    Ok(String::from_utf8_lossy(&kept).trim().to_string())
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
    let mut on_ready = Some(on_ready);
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(pcm_bytes_read);
        }
        let count = match reader.read(&mut bytes[carry_len..]) {
            Ok(0) if carry_len != 0 => {
                return Err("FFmpeg produced an incomplete stereo PCM frame".into());
            }
            Ok(0) => return Ok(pcm_bytes_read),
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
            if let Some(ready) = on_ready.take() {
                ready();
            }
            let mut offset = 0;
            while offset < samples.len() {
                if cancel.load(Ordering::Acquire) {
                    return Ok(pcm_bytes_read);
                }
                let offered = samples.len() - offset;
                let accepted = push_pcm(&samples[offset..]).min(offered);
                offset += accepted;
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
    reader: Option<JoinHandle<()>>,
}

impl FfmpegPcmStream {
    /// `push_pcm` returns the number of interleaved f32 samples accepted.
    /// Callbacks run on the reader thread; cancellation suppresses terminal callbacks.
    pub fn spawn<FPush, FReady, FEof, FErr>(
        input: String,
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
        FErr: FnOnce(String) + Send + 'static,
    {
        let bin = resolve_ffmpeg_bin();
        let mut command = Command::new(&bin);
        hide_window(&mut command);
        let child = command
            .args(build_ffmpeg_args(&input, start_sec))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("Failed to start FFmpeg ('{}'): {err}", bin.display()))?;
        let active_pid = Arc::new(Mutex::new(Some(child.id())));
        let mut child = ChildGuard {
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
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_ref = Arc::clone(&cancel);
        let pid_ref = Arc::clone(&active_pid);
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
                        if !cancel_ref.load(Ordering::Acquire) {
                            on_error(format!("Failed to start FFmpeg stderr reader: {err}"));
                        }
                        return;
                    }
                };
                let pcm = read_pcm(stdout, &cancel_ref, push_pcm, on_ready);
                if pcm.is_err() || cancel_ref.load(Ordering::Acquire) {
                    kill_active_pid(&pid_ref);
                }
                let status = child.wait();
                drop(child);
                let stderr = stderr_reader
                    .join()
                    .map_err(|_| "FFmpeg stderr reader panicked".to_string())
                    .and_then(|result| result);
                if cancel_ref.load(Ordering::Acquire) {
                    return;
                }
                match (pcm, status, stderr) {
                    (Err(err), _, _) => on_error(err),
                    (_, Err(err), _) => on_error(format!("Failed to wait for FFmpeg: {err}")),
                    (_, _, Err(err)) => on_error(err),
                    (Ok(count), Ok(status), Ok(stderr)) => {
                        if status.success() && count > 0 {
                            on_eof();
                        } else {
                            on_error(classify_ffmpeg_error(&stderr, count, status.code()));
                        }
                    }
                }
            })
            .map_err(|err| format!("Failed to start FFmpeg reader: {err}"))?;
        Ok(Self {
            cancel,
            active_pid,
            reader: Some(reader),
        })
    }

    pub fn stop(&mut self) {
        self.cancel.store(true, Ordering::Release);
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
    fn http_args_enable_reconnect_before_input() {
        assert_eq!(
            build_ffmpeg_args("HTTPS://cdn.test/song?a=1&b=2", 0.0),
            [
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-reconnect",
                "1",
                "-reconnect_streamed",
                "1",
                "-reconnect_delay_max",
                "5",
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
    fn seek_is_formatted_to_milliseconds_before_input() {
        for input in ["song.wav", "http://cdn.test/song"] {
            let args = build_ffmpeg_args(input, 12.34567);
            let seek = args.iter().position(|arg| arg == "-ss").unwrap();
            assert_eq!(&args[seek..seek + 4], ["-ss", "12.346", "-i", input]);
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
            assert_eq!(
                classify_ffmpeg_error(stderr, 0, Some(1)),
                "No audio stream in file"
            );
        }
        assert_eq!(
            classify_ffmpeg_error("", 0, Some(0)),
            "No audio stream in file"
        );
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
    fn incomplete_frames_fail_without_announcing_ready() {
        let ready = Cell::new(false);
        let result = read_pcm(
            Cursor::new(vec![0; FRAME_BYTES - 1]),
            &AtomicBool::new(false),
            |_| panic!("incomplete frames must not be offered"),
            || ready.set(true),
        );
        assert!(result.unwrap_err().contains("incomplete stereo PCM frame"));
        assert!(!ready.get());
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
}
