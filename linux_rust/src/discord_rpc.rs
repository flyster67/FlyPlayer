//! Zero-crate Discord IPC Rich Presence client.
//!
//! A worker is only spawned when Rich Presence is enabled. Paused and stopped
//! states park the worker on its channel, so they cost no idle CPU.

#[cfg(unix)]
use std::env;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::config::{AppConfig, DEFAULT_DISCORD_CLIENT_ID};
use crate::types::Track;

#[cfg(unix)]
type IpcStream = std::os::unix::net::UnixStream;
#[cfg(windows)]
use pipe::{IpcStream, Shutdown};
#[cfg(unix)]
#[derive(Clone)]
struct Shutdown;
#[cfg(unix)]
impl Shutdown {
    fn new() -> io::Result<Self> {
        Ok(Self)
    }
    fn signal(&self) {}
}

#[cfg(windows)]
mod pipe {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::ptr::{null, null_mut};

    const FILE_FLAG_OVERLAPPED: u32 = 0x40000000;
    const ERROR_IO_PENDING: i32 = 997;
    const WAIT_TIMEOUT: u32 = 258;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: [u32; 2],
        event: RawHandle,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateEventW(attrs: RawHandle, manual: i32, initial: i32, name: *const u16)
            -> RawHandle;
        fn SetEvent(event: RawHandle) -> i32;
        fn WaitForMultipleObjects(count: u32, handles: *const RawHandle, all: i32, ms: u32) -> u32;
        fn WaitForSingleObject(handle: RawHandle, ms: u32) -> u32;
        fn ReadFile(
            file: RawHandle,
            data: *mut u8,
            len: u32,
            done: *mut u32,
            op: *mut Overlapped,
        ) -> i32;
        fn WriteFile(
            file: RawHandle,
            data: *const u8,
            len: u32,
            done: *mut u32,
            op: *mut Overlapped,
        ) -> i32;
        fn CancelIoEx(file: RawHandle, op: *mut Overlapped) -> i32;
        fn GetOverlappedResult(
            file: RawHandle,
            op: *mut Overlapped,
            done: *mut u32,
            wait: i32,
        ) -> i32;
    }

    fn event() -> io::Result<OwnedHandle> {
        let raw = unsafe { CreateEventW(null_mut(), 1, 0, null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    #[derive(Clone)]
    pub(super) struct Shutdown(Arc<OwnedHandle>);
    impl Shutdown {
        pub(super) fn new() -> io::Result<Self> {
            event().map(Arc::new).map(Self)
        }
        pub(super) fn signal(&self) {
            unsafe {
                SetEvent(self.0.as_raw_handle());
            }
        }
    }

    // Cancellation normally completes immediately. Never hold the caller hostage
    // if a kernel driver is slow completing a cancelled IRP.
    pub(super) fn join(worker: JoinHandle<()>) {
        if unsafe { WaitForSingleObject(worker.as_raw_handle(), IO_TIMEOUT.as_millis() as u32) }
            == 0
        {
            let _ = worker.join();
        }
    }

    pub(super) struct IpcStream {
        file: File,
        shutdown: Shutdown,
        deadline: Instant,
    }

    impl IpcStream {
        pub(super) fn open(path: &str, shutdown: &Shutdown) -> io::Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(FILE_FLAG_OVERLAPPED)
                .open(path)?;
            Ok(Self {
                file,
                shutdown: shutdown.clone(),
                deadline: Instant::now() + IO_TIMEOUT,
            })
        }

        pub(super) fn begin_frame(&mut self) {
            self.deadline = Instant::now() + IO_TIMEOUT;
        }

        // The same deadline covers every partial transfer in this frame. Keep
        // both the borrowed buffer and OVERLAPPED alive through kernel completion.
        fn transfer(
            &self,
            start: impl FnOnce(RawHandle, *mut Overlapped) -> i32,
        ) -> io::Result<usize> {
            let stop = self.shutdown.0.as_raw_handle();
            if unsafe { WaitForSingleObject(stop, 0) } == 0 {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            if Instant::now() >= self.deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let done = event()?;
            let mut op = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: [0; 2],
                event: done.as_raw_handle(),
            };
            let op = std::ptr::addr_of_mut!(op);
            let file = self.file.as_raw_handle();
            let mut bytes = 0;
            if start(file, op) == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_IO_PENDING) {
                    return Err(error);
                }
                let handles = [stop, done.as_raw_handle()];
                let ms = self
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u32;
                let result = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, ms) };
                if result != 1 {
                    let error = match result {
                        0 => io::ErrorKind::ConnectionAborted.into(),
                        WAIT_TIMEOUT => io::ErrorKind::TimedOut.into(),
                        _ => io::Error::last_os_error(),
                    };
                    unsafe {
                        CancelIoEx(file, op);
                        GetOverlappedResult(file, op, &mut bytes, 1);
                    }
                    return Err(error);
                }
            }
            if unsafe { GetOverlappedResult(file, op, &mut bytes, 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(bytes as usize)
        }
    }

    impl Read for IpcStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.transfer(|file, op| unsafe {
                ReadFile(file, buf.as_mut_ptr(), buf.len() as u32, null_mut(), op)
            })
        }
    }

    impl Write for IpcStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.transfer(|file, op| unsafe {
                WriteFile(file, buf.as_ptr(), buf.len() as u32, null_mut(), op)
            })
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn silent_named_pipe_times_out_and_shutdown_cancels_an_inflight_read() {
        #[link(name = "kernel32")]
        extern "system" {
            fn CreateNamedPipeW(
                name: *const u16,
                access: u32,
                mode: u32,
                instances: u32,
                output: u32,
                input: u32,
                timeout: u32,
                security: RawHandle,
            ) -> RawHandle;
        }
        let path = format!(r"\\.\pipe\flyplayer-discord-test-{}", std::process::id());
        let wide: Vec<_> = path.encode_utf16().chain(Some(0)).collect();
        let raw = unsafe { CreateNamedPipeW(wide.as_ptr(), 3, 0, 1, 1024, 1024, 0, null_mut()) };
        assert_ne!(raw as isize, -1, "{}", io::Error::last_os_error());
        let _server = unsafe { OwnedHandle::from_raw_handle(raw) };
        let shutdown = Shutdown::new().unwrap();
        let mut stream = IpcStream::open(&path, &shutdown).unwrap();
        assert_eq!(
            stream.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        let (tx, rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            stream.deadline = Instant::now() + Duration::from_secs(10);
            tx.send(()).unwrap();
            stream.read(&mut [0]).unwrap_err().kind()
        });
        rx.recv_timeout(IO_TIMEOUT).unwrap();
        thread::sleep(Duration::from_millis(30));
        shutdown.signal();
        assert_eq!(reader.join().unwrap(), io::ErrorKind::ConnectionAborted);
    }
}

pub const STATE_OFF: u8 = 0;
pub const STATE_WAITING: u8 = 1;
pub const STATE_CONNECTED: u8 = 2;

const DEFAULT_ICON_KEY: &str = "flyplayer_icon";
const MAX_FIELD_BYTES: usize = 128;
const MAX_URL_BYTES: usize = 512;
const MAX_FRAME_BYTES: u32 = 16 * 1024 * 1024;
const MAX_RETAINED_BUF_CAP: usize = 8192;
const IO_TIMEOUT: Duration = Duration::from_millis(500);
const DEBOUNCE: Duration = Duration::from_millis(500);
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;
const OP_PING: u32 = 3;
const OP_PONG: u32 = 4;

/// Everything needed for one presence update. `show_song` and `icon_key` travel
/// with each update so live config edits need no restart.
#[derive(Clone, Debug)]
pub struct PlaybackSnapshot {
    pub track: Option<Track>,
    pub playing: bool,
    pub paused: bool,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub show_song: bool,
    pub icon_key: String,
}

/// Owns the optional worker thread and exposes its connection state.
pub struct DiscordRpc {
    tx: Option<Sender<Message>>,
    worker: Option<JoinHandle<()>>,
    shutdown: Option<Shutdown>,
    state: Arc<AtomicU8>,
}

impl DiscordRpc {
    /// Starts a worker when enabled, using the built-in client ID if unset.
    pub fn from_config(config: &AppConfig) -> Self {
        Self::start(config.discord_rpc, resolved_client_id(config))
    }

    fn start(enabled: bool, client_id: String) -> Self {
        let state = Arc::new(AtomicU8::new(if enabled {
            STATE_WAITING
        } else {
            STATE_OFF
        }));
        if !enabled {
            return Self {
                tx: None,
                worker: None,
                shutdown: None,
                state,
            };
        }
        let Ok(shutdown) = Shutdown::new() else {
            state.store(STATE_OFF, Relaxed);
            return Self {
                tx: None,
                worker: None,
                shutdown: None,
                state,
            };
        };
        let signal = shutdown.clone();
        let (tx, rx) = mpsc::channel();
        let worker_state = Arc::clone(&state);
        match thread::Builder::new()
            .name("discord-rpc".into())
            .stack_size(128 * 1024)
            .spawn(move || run_worker(client_id, rx, worker_state, signal))
        {
            Ok(worker) => Self {
                tx: Some(tx),
                worker: Some(worker),
                shutdown: Some(shutdown),
                state,
            },
            Err(_) => {
                state.store(STATE_OFF, Relaxed);
                Self {
                    tx: None,
                    worker: None,
                    shutdown: None,
                    state,
                }
            }
        }
    }

    /// Queues a snapshot. Rapid skips/seeks are coalesced by the 500ms debounce.
    pub fn update(&self, snapshot: PlaybackSnapshot) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Message::Update(snapshot));
        }
    }

    /// 0 = off, 1 = waiting for Discord, 2 = connected.
    pub fn state(&self) -> u8 {
        self.state.load(Relaxed)
    }

    /// Clears the presence and closes the IPC socket.
    pub fn shutdown(&mut self) {
        self.close();
    }

    fn close(&mut self) {
        if let Some(signal) = self.shutdown.take() {
            signal.signal();
        }
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Message::Close);
        }
        if let Some(worker) = self.worker.take() {
            #[cfg(windows)]
            pipe::join(worker);
            #[cfg(unix)]
            let _ = worker.join();
        }
        self.state.store(STATE_OFF, Relaxed);
    }
}

impl Drop for DiscordRpc {
    fn drop(&mut self) {
        self.close();
    }
}

fn resolved_client_id(config: &AppConfig) -> String {
    let client_id = config.discord_client_id.trim();
    if client_id.is_empty() {
        DEFAULT_DISCORD_CLIENT_ID.into()
    } else {
        client_id.into()
    }
}

enum Message {
    Update(PlaybackSnapshot),
    Close,
}

type Fingerprint = (String, String, String, bool, bool, String);

struct SentPresence {
    fingerprint: Fingerprint,
    start: Option<i64>,
    duration_secs: f64,
}

fn fingerprint(snapshot: &PlaybackSnapshot) -> Fingerprint {
    let track = snapshot.track.as_ref();
    let icon = snapshot.icon_key.trim();
    (
        track.map_or_else(String::new, |t| t.title.clone()),
        track.map_or_else(String::new, |t| t.artist.clone()),
        track.map_or_else(String::new, |t| t.url.clone()),
        snapshot.paused,
        snapshot.show_song,
        if icon.is_empty() { DEFAULT_ICON_KEY } else { icon }.to_string(),
    )
}

fn run_worker(client_id: String, rx: Receiver<Message>, state: Arc<AtomicU8>, shutdown: Shutdown) {
    let (mut stream, mut latest, mut wake_at): (
        Option<IpcStream>,
        Option<PlaybackSnapshot>,
        Option<Instant>,
    ) = (None, None, None);
    let (mut retry, mut sent): (usize, Option<SentPresence>) = (0, None);
    let mut buf = Vec::with_capacity(1024);

    loop {
        if wake_at.is_some_and(|deadline| Instant::now() >= deadline) {
            wake_at = None;
            if let Some(snapshot) = latest.clone() {
                if snapshot.playing && stream.is_none() {
                    match connect(&client_id, &mut buf, &shutdown) {
                        Ok(socket) => {
                            stream = Some(socket);
                            state.store(STATE_CONNECTED, Relaxed);
                            retry = 0;
                            sent = None;
                        }
                        Err(_) => {
                            state.store(STATE_WAITING, Relaxed);
                            schedule_retry(&mut retry, &mut wake_at);
                        }
                    }
                }
                if let Some(socket) = stream.as_mut() {
                    if send_presence(socket, &mut buf, &snapshot, &mut sent).is_err() {
                        stream = None;
                        sent = None;
                        state.store(STATE_WAITING, Relaxed);
                        if snapshot.playing {
                            retry = 0;
                            schedule_retry(&mut retry, &mut wake_at);
                        }
                    }
                }
                if snapshot.playing && stream.is_none() && wake_at.is_none() {
                    schedule_retry(&mut retry, &mut wake_at);
                }
            }
        }

        let message = match wake_at {
            Some(deadline) => {
                let wait = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(message) => Some(message),
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            None => match rx.recv() {
                Ok(message) => Some(message),
                Err(_) => break,
            },
        };

        match message {
            Some(Message::Update(snapshot)) => {
                let was_playing = latest.as_ref().is_some_and(|current| current.playing);
                // Keep a pending 5s/30s/60s retry deadline intact while playing.
                let backoff = stream.is_none() && snapshot.playing && was_playing && wake_at.is_some();
                latest = Some(snapshot);
                if !backoff {
                    if stream.is_none() && !was_playing {
                        retry = 0;
                    }
                    wake_at = Some(Instant::now() + DEBOUNCE);
                }
                if latest.as_ref().is_some_and(|current| !current.playing) && stream.is_none() {
                    retry = 0;
                }
            }
            Some(Message::Close) | None => {
                if let Some(socket) = stream.as_mut() {
                    send_close(socket, &mut buf);
                }
                break;
            }
        }
    }
}

fn schedule_retry(retry: &mut usize, wake_at: &mut Option<Instant>) {
    let delay = RETRY_DELAYS[(*retry).min(RETRY_DELAYS.len() - 1)];
    *retry = (*retry + 1).min(RETRY_DELAYS.len() - 1);
    *wake_at = Some(Instant::now() + delay);
}

fn connect(client_id: &str, buf: &mut Vec<u8>, shutdown: &Shutdown) -> io::Result<IpcStream> {
    let mut stream = connect_socket(shutdown)?;
    #[cfg(unix)]
    {
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
    }
    let payload = json!({"v": 1, "client_id": client_id}).to_string();
    send_frame(&mut stream, buf, OP_HANDSHAKE, payload.as_bytes())?;
    drain_reply(&mut stream, buf)?;
    Ok(stream)
}

#[cfg(unix)]
fn connect_socket(_: &Shutdown) -> io::Result<IpcStream> {
    for index in 0..=9 {
        for path in candidate_paths(index) {
            if let Ok(stream) = UnixStream::connect(&path) {
                return Ok(stream);
            }
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "Discord IPC socket not found"))
}

#[cfg(windows)]
fn connect_socket(shutdown: &Shutdown) -> io::Result<IpcStream> {
    for slot in 0..10 {
        let path = format!(r"\\.\pipe\discord-ipc-{slot}");
        if let Ok(stream) = IpcStream::open(&path, shutdown) {
            return Ok(stream);
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "Discord IPC pipe not found"))
}

#[cfg(unix)]
fn candidate_paths(index: u8) -> Vec<PathBuf> {
    let name = format!("discord-ipc-{index}");
    let mut paths = Vec::with_capacity(4);
    if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        let runtime = PathBuf::from(runtime);
        paths.push(runtime.join(&name));
        paths.push(runtime.join("app/com.discordapp.Discord").join(&name));
        paths.push(runtime.join("snap.discord").join(&name));
    }
    let temp = env::var_os("TMPDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(&name);
    if !paths.contains(&temp) {
        paths.push(temp);
    }
    paths
}

fn send_frame(
    stream: &mut IpcStream,
    buf: &mut Vec<u8>,
    opcode: u32,
    payload: &[u8],
) -> io::Result<()> {
    buf.clear();
    buf.reserve(payload.len() + 8);
    buf.extend_from_slice(&opcode.to_le_bytes());
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(payload);
    #[cfg(windows)]
    stream.begin_frame();
    stream.write_all(buf)
}

#[cfg(all(test, unix))]
fn read_frame(stream: &mut IpcStream, buf: &mut Vec<u8>) -> io::Result<u32> {
    let mut header = [0u8; 8];
    stream.read_exact(&mut header)?;
    let opcode = u32::from_le_bytes(header[0..4].try_into().expect("opcode"));
    let len = u32::from_le_bytes(header[4..8].try_into().expect("length"));
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    buf.clear();
    buf.resize(len as usize, 0);
    stream.read_exact(buf)?;
    Ok(opcode)
}

/// Always consumes one reply frame without growing `buf`; answers PING with PONG.
fn drain_reply(stream: &mut IpcStream, buf: &mut Vec<u8>) -> io::Result<()> {
    #[cfg(windows)]
    stream.begin_frame();
    let mut header = [0u8; 8];
    stream.read_exact(&mut header)?;
    let opcode = u32::from_le_bytes(header[0..4].try_into().expect("opcode"));
    let len = u32::from_le_bytes(header[4..8].try_into().expect("length"));
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut scratch = [0u8; 1024];
    let mut remaining = len as usize;
    while remaining > 0 {
        let n = remaining.min(scratch.len());
        stream.read_exact(&mut scratch[..n])?;
        remaining -= n;
    }
    if opcode == OP_PING {
        send_frame(stream, buf, OP_PONG, &[])?;
    }
    if buf.capacity() > MAX_RETAINED_BUF_CAP {
        buf.clear();
        buf.shrink_to(MAX_RETAINED_BUF_CAP);
    }
    Ok(())
}

fn send_presence(
    stream: &mut IpcStream,
    buf: &mut Vec<u8>,
    snapshot: &PlaybackSnapshot,
    sent: &mut Option<SentPresence>,
) -> io::Result<()> {
    let activity = build_activity(snapshot, now_ms());
    let new_fingerprint = fingerprint(snapshot);
    let start = activity.get("timestamps").and_then(|t| t.get("start")).and_then(Value::as_i64);

    if let Some(previous) = sent.as_ref() {
        if previous.fingerprint == new_fingerprint && previous.duration_secs == snapshot.duration_secs {
            let unchanged = match (previous.start, start) {
                (Some(old), Some(new)) => old.abs_diff(new) <= 2000,
                (None, None) => true,
                _ => false,
            };
            if unchanged {
                return Ok(());
            }
        }
    }

    let payload = json!({
        "cmd": "SET_ACTIVITY",
        "args": {"pid": std::process::id(), "activity": activity},
        "nonce": fresh_nonce(),
    })
    .to_string();
    send_frame(stream, buf, OP_FRAME, payload.as_bytes())?;
    drain_reply(stream, buf)?;
    *sent = Some(SentPresence {
        fingerprint: new_fingerprint,
        start,
        duration_secs: snapshot.duration_secs,
    });
    Ok(())
}

fn send_close(stream: &mut IpcStream, buf: &mut Vec<u8>) {
    let payload = json!({
        "cmd": "SET_ACTIVITY",
        "args": {"pid": std::process::id(), "activity": Value::Null},
        "nonce": fresh_nonce(),
    })
    .to_string();
    let _ = send_frame(stream, buf, OP_FRAME, payload.as_bytes());
    let _ = send_frame(stream, buf, OP_CLOSE, &[]);
}

fn build_activity(snapshot: &PlaybackSnapshot, now_ms: i64) -> Value {
    let icon = snapshot.icon_key.trim();
    let icon = if icon.is_empty() { DEFAULT_ICON_KEY } else { icon };
    let mut activity = json!({
        "type": 2,
        "assets": {"large_image": safe_field(icon), "large_text": "FlyPlayer"},
    });

    if !snapshot.show_song {
        activity["details"] = json!("FlyPlayer");
        let listening = snapshot.track.is_some() && (snapshot.playing || snapshot.paused);
        activity["state"] = json!(if listening { "Listening to music" } else { "Idle" });
        return activity;
    }

    let Some(track) = snapshot.track.as_ref() else {
        activity["details"] = json!("FlyPlayer");
        activity["state"] = json!(if snapshot.playing { "Listening to music" } else { "Idle" });
        return activity;
    };

    activity["details"] = json!(safe_field(&track.title));
    let artist = track.artist.trim();
    let mut state = if artist.is_empty() {
        if track.source.eq_ignore_ascii_case("TikTok") { "TikTok" } else { "Local Library" }.to_string()
    } else {
        artist.to_string()
    };
    if snapshot.paused {
        state = format!("Paused · {state}");
    }
    activity["state"] = json!(safe_field(&state));

    if snapshot.playing && !snapshot.paused && snapshot.duration_secs > 0.0 {
        let start_ms = now_ms.saturating_sub((snapshot.position_secs.max(0.0) * 1000.0).round() as i64);
        let end_ms = start_ms.saturating_add((snapshot.duration_secs * 1000.0).round() as i64);
        activity["timestamps"] = json!({"start": start_ms, "end": end_ms});
    }

    if let Some(url) = canonical_track_url(track) {
        if url.len() <= MAX_URL_BYTES {
            activity["details_url"] = json!(url);
            activity["buttons"] = json!([{"label": "Open Track", "url": url}]);
        }
    }
    activity
}

/// Accepts canonical YouTube/SoundCloud web pages, never local files or raw
/// CDN/stream URLs.
fn canonical_track_url(track: &Track) -> Option<String> {
    let url = track.url.trim();
    let lower = url.to_ascii_lowercase();
    if !url.starts_with("https://")
        || url.chars().any(char::is_whitespace)
        || lower.contains("googlevideo")
        || lower.contains("sndcdn")
        || lower.contains("tiktok")
    {
        return None;
    }
    let rest = &url["https://".len()..];
    let slash = rest.find('/').unwrap_or(rest.len());
    let host = rest[..slash].split('?').next().unwrap_or("").to_ascii_lowercase();
    let path = if slash < rest.len() { &rest[slash..] } else { "" };

    let canonical = if track.source.eq_ignore_ascii_case("YouTube")
        && matches!(
            host.as_str(),
            "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be"
        )
    {
        if host == "youtu.be" {
            path.len() > 1
        } else {
            path.starts_with("/watch") || path.starts_with("/shorts/") || path.starts_with("/live/")
        }
    } else if track.source.eq_ignore_ascii_case("SoundCloud")
        && matches!(host.as_str(), "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com")
    {
        path.split('/').filter(|part| !part.is_empty()).count() >= 2 && !path.starts_with("/stream")
    } else {
        false
    };
    canonical.then(|| url.to_string())
}

/// Pads 1-byte strings and truncates on a UTF-8 boundary at <=128 bytes.
fn safe_field(input: &str) -> String {
    let input = input.trim();
    let mut end = input.len().min(MAX_FIELD_BYTES);
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut value = input[..end].to_string();
    if value.len() == 1 {
        value.push(' ');
    }
    value
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn fresh_nonce() -> String {
    static NONCE: AtomicU64 = AtomicU64::new(1);
    format!("{}-{}", std::process::id(), NONCE.fetch_add(1, Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_id_defaults_and_blank_fallback() {
        let mut config = AppConfig::default();
        assert_eq!(resolved_client_id(&config), DEFAULT_DISCORD_CLIENT_ID);
        assert_eq!(DiscordRpc::from_config(&config).state(), STATE_WAITING);

        for client_id in ["", " \t\r\n "] {
            config.discord_client_id = client_id.into();
            assert_eq!(resolved_client_id(&config), DEFAULT_DISCORD_CLIENT_ID);
            assert_eq!(DiscordRpc::from_config(&config).state(), STATE_WAITING);
        }
    }

    #[test]
    fn client_id_custom_override_is_trimmed() {
        for client_id in ["9876543210", " \t9876543210\n "] {
            let config = AppConfig {
                discord_client_id: client_id.into(),
                ..AppConfig::default()
            };
            assert_eq!(resolved_client_id(&config), "9876543210");
        }
    }

    #[test]
    fn disabled_rpc_stays_off() {
        for client_id in [DEFAULT_DISCORD_CLIENT_ID, "", " \t\r\n ", "9876543210"] {
            let config = AppConfig {
                discord_rpc: false,
                discord_client_id: client_id.into(),
                ..AppConfig::default()
            };
            let rpc = DiscordRpc::from_config(&config);
            rpc.update(snapshot(None, true));
            assert_eq!(rpc.state(), STATE_OFF);
            assert!(rpc.tx.is_none());
            assert!(rpc.worker.is_none());
        }
    }

    fn snapshot(track: Option<Track>, show_song: bool) -> PlaybackSnapshot {
        PlaybackSnapshot {
            track,
            playing: true,
            paused: false,
            position_secs: 10.0,
            duration_secs: 180.0,
            show_song,
            icon_key: "custom_icon".into(),
        }
    }

    fn track(source: &str, url: &str) -> Track {
        Track {
            title: "Song Title".into(),
            artist: "Song Artist".into(),
            url: url.into(),
            source: source.into(),
            duration: 180,
            ..Track::default()
        }
    }

    #[test]
    #[cfg(unix)]
    fn shutdown_does_not_consume_or_wait_for_an_ack() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        server.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let mut buf = Vec::new();
        send_frame(&mut server, &mut buf, OP_FRAME, b"ack").unwrap();
        send_close(&mut client, &mut buf);
        assert_eq!(read_frame(&mut server, &mut buf).unwrap(), OP_FRAME);
        assert_eq!(read_frame(&mut server, &mut buf).unwrap(), OP_CLOSE);
        assert_eq!(read_frame(&mut client, &mut buf).unwrap(), OP_FRAME);
        assert_eq!(buf, b"ack");
    }

    #[test]
    #[cfg(unix)]
    fn frame_header_is_little_endian_and_roundtrips() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        writer.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        reader.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let mut buf = Vec::with_capacity(1024);
        let payload = br#"{"v":1,"client_id":"123"}"#;

        send_frame(&mut writer, &mut buf, OP_HANDSHAKE, payload).unwrap();
        assert_eq!(&buf[0..4], &0u32.to_le_bytes());
        assert_eq!(&buf[4..8], &(payload.len() as u32).to_le_bytes());

        let opcode = read_frame(&mut reader, &mut buf).unwrap();
        assert_eq!(opcode, OP_HANDSHAKE);
        assert_eq!(buf, payload);
    }

    #[test]
    fn safe_field_pads_one_byte_and_respects_utf8_boundaries() {
        assert_eq!(safe_field("a"), "a ");
        assert_eq!(safe_field("é"), "é");

        let long = "é".repeat(100);
        let clamped = safe_field(&long);
        assert!(clamped.len() <= MAX_FIELD_BYTES);
        assert!(clamped.is_char_boundary(clamped.len()));
        assert_eq!(clamped.chars().count(), MAX_FIELD_BYTES / 2);
        assert!(long.starts_with(&clamped));
    }

    #[test]
    fn canonical_web_urls_emit_details_url_and_button() {
        let youtube = track("YouTube", "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        let activity = build_activity(&snapshot(Some(youtube), true), 1_000);
        assert_eq!(activity["details_url"], "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(activity["buttons"][0]["label"], "Open Track");
        assert_eq!(activity["buttons"][0]["url"], "https://www.youtube.com/watch?v=dQw4w9WgXcQ");

        let soundcloud = track("SoundCloud", "https://soundcloud.com/artist/track-name");
        let activity = build_activity(&snapshot(Some(soundcloud), true), 1_000);
        assert_eq!(activity["details_url"], "https://soundcloud.com/artist/track-name");
        assert!(activity["buttons"].is_array());
    }

    #[test]
    fn local_tiktok_and_raw_stream_urls_are_omitted() {
        let cases = [
            track("Local", "/home/user/Music/song.mp3"),
            track("Local", "file:///home/user/Music/song.mp3"),
            track("TikTok", "https://www.tiktok.com/@user/video/123"),
            track("YouTube", "https://rr3---sn-abc.googlevideo.com/videoplayback?id=1"),
            track("SoundCloud", "https://cf-media.sndcdn.com/stream/123.128.mp3"),
        ];
        for track in cases {
            let activity = build_activity(&snapshot(Some(track), true), 1_000);
            assert!(activity.get("details_url").is_none());
            assert!(activity.get("buttons").is_none());
        }
    }

    #[test]
    fn show_song_false_hides_track_metadata() {
        let youtube = track("YouTube", "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        let activity = build_activity(&snapshot(Some(youtube), false), 1_000);

        assert_eq!(activity["details"], "FlyPlayer");
        assert_eq!(activity["state"], "Listening to music");
        assert!(activity.get("timestamps").is_none());
        assert!(activity.get("details_url").is_none());
        assert!(activity.get("buttons").is_none());
        assert!(!activity.to_string().contains("Song Title"));
        assert!(!activity.to_string().contains("Song Artist"));
    }

    #[test]
    fn timestamps_are_unix_milliseconds() {
        let mut snapshot = snapshot(Some(track("Local", "/music/song.mp3")), true);
        snapshot.duration_secs = 180.4567;
        let now = now_ms();
        for position in [-1.5, 10.1234] {
            snapshot.position_secs = position;
            let activity = build_activity(&snapshot, now);
            let start = activity["timestamps"]["start"].as_i64().unwrap();
            let end = activity["timestamps"]["end"].as_i64().unwrap();

            assert!(start > 1_000_000_000_000);
            assert!(end > 1_000_000_000_000);
            assert_eq!(start, now - (position.max(0.0) * 1000.0).round() as i64);
            assert_eq!(end - start, (snapshot.duration_secs * 1000.0).round() as i64);
        }
    }

    #[test]
    fn timestamps_omitted_when_duration_unknown_or_paused() {
        let mut snapshot = snapshot(Some(track("Local", "/music/song.mp3")), true);
        for duration in [-1.0, 0.0] {
            snapshot.duration_secs = duration;
            assert!(build_activity(&snapshot, now_ms()).get("timestamps").is_none());
        }
        snapshot.duration_secs = 180.0;
        snapshot.paused = true;
        assert!(build_activity(&snapshot, now_ms()).get("timestamps").is_none());
        snapshot.paused = false;
        snapshot.playing = false;
        assert!(build_activity(&snapshot, now_ms()).get("timestamps").is_none());
    }

    #[test]
    #[cfg(unix)]
    fn duration_changes_are_not_deduplicated() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        server.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let (mut client_buf, mut server_buf) = (Vec::new(), Vec::new());
        let mut sent = None;
        let mut snapshot = snapshot(Some(track("Local", "/music/song.mp3")), true);

        for duration in [0.0, 180.125, 180.375, 180.3751, 0.0, 180.375] {
            snapshot.duration_secs = duration;
            send_frame(&mut server, &mut server_buf, OP_FRAME, b"{}").unwrap();
            send_presence(&mut client, &mut client_buf, &snapshot, &mut sent).unwrap();
            assert_eq!(read_frame(&mut server, &mut server_buf).unwrap(), OP_FRAME);
        }
    }

    #[test]
    #[cfg(unix)]
    fn dedup_compares_timestamp_drift_in_milliseconds() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        server.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let (mut client_buf, mut server_buf) = (Vec::new(), Vec::new());
        let snapshot = snapshot(Some(track("Local", "/music/song.mp3")), true);
        let start = build_activity(&snapshot, now_ms())["timestamps"]["start"].as_i64().unwrap();
        let mut sent = Some(SentPresence {
            fingerprint: fingerprint(&snapshot),
            start: Some(start + 1000),
            duration_secs: snapshot.duration_secs,
        });

        send_presence(&mut client, &mut client_buf, &snapshot, &mut sent).unwrap();
        server.set_nonblocking(true).unwrap();
        assert_eq!(read_frame(&mut server, &mut server_buf).unwrap_err().kind(), io::ErrorKind::WouldBlock);

        sent.as_mut().unwrap().start = Some(start + 10_000);
        server.set_nonblocking(false).unwrap();
        send_frame(&mut server, &mut server_buf, OP_FRAME, b"{}").unwrap();
        send_presence(&mut client, &mut client_buf, &snapshot, &mut sent).unwrap();
        assert_eq!(read_frame(&mut server, &mut server_buf).unwrap(), OP_FRAME);
    }

    #[test]
    fn worker_parks_after_debounce_and_wakes_for_shutdown() {
        let (tx, rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            run_worker(
                String::new(),
                rx,
                Arc::new(AtomicU8::new(STATE_WAITING)),
                Shutdown::new().unwrap(),
            );
            done_tx.send(()).unwrap();
        });
        let mut idle = snapshot(None, true);
        idle.playing = false;
        tx.send(Message::Update(idle)).unwrap();
        assert!(matches!(
            done_rx.recv_timeout(DEBOUNCE + Duration::from_millis(200)),
            Err(RecvTimeoutError::Timeout)
        ));
        tx.send(Message::Close).unwrap();
        done_rx.recv_timeout(IO_TIMEOUT).unwrap();
        worker.join().unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn drain_reply_discards_large_frame_without_growing_buf() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        server.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        let payload = vec![b'x'; 32 * 1024];
        let writer = thread::spawn(move || {
            let mut sbuf = Vec::new();
            send_frame(&mut server, &mut sbuf, OP_FRAME, &payload).unwrap();
        });
        let mut buf = Vec::with_capacity(1024);
        drain_reply(&mut client, &mut buf).unwrap();
        writer.join().unwrap();
        assert!(buf.capacity() <= MAX_RETAINED_BUF_CAP);
    }
}
