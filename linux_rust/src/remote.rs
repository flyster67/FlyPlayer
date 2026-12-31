//! Unix-socket CLI remote control (`flyplayer --toggle|--next|--prev|--status|--join-jam`).
//!
//! On Linux, binds a `UnixListener` at `$XDG_RUNTIME_DIR/flyplayer.sock`
//! (falling back to `/tmp/flyplayer-<uid>.sock`) on a single 128 KiB thread
//! using blocking `accept()` for 0.00% idle CPU.

#[cfg(any(target_os = "linux", test))]
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaCommand {
    Activate,
    #[cfg(target_os = "linux")]
    SetVolume(u8),
    Toggle,
    Play,
    Pause,
    Next,
    Previous,
    Stop,
    JoinJam(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteRequest {
    Command(MediaCommand),
    Status,
    #[cfg(target_os = "linux")]
    JoinJam(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    RunApp,
    Remote(RemoteRequest),
    JoinJam(String),
    PrintHelp,
    PrintVersion,
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteStatus {
    pub status: &'static str,
    pub title: String,
    pub artist: String,
    pub source: String,
    pub position: f64,
    pub duration: f64,
}

impl Default for RemoteStatus {
    fn default() -> Self {
        Self {
            status: "Stopped",
            title: String::new(),
            artist: String::new(),
            source: String::new(),
            position: 0.0,
            duration: 0.0,
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn clamp_tenths(val: f64) -> f64 {
    if !val.is_finite() || val <= 0.0 {
        0.0
    } else {
        (val * 10.0).round() / 10.0
    }
}

#[cfg(any(target_os = "linux", test))]
impl RemoteStatus {
    pub fn to_compact_json(&self) -> String {
        let pos = clamp_tenths(self.position);
        let dur = clamp_tenths(self.duration);
        let title = serde_json::to_string(&self.title).unwrap_or_else(|_| "\"\"".into());
        let artist = serde_json::to_string(&self.artist).unwrap_or_else(|_| "\"\"".into());
        let source = serde_json::to_string(&self.source).unwrap_or_else(|_| "\"\"".into());
        let status = serde_json::to_string(self.status).unwrap_or_else(|_| "\"Stopped\"".into());
        let mut out = String::with_capacity(128);
        let _ = write!(
            out,
            "{{\"status\":{status},\"title\":{title},\"artist\":{artist},\"source\":{source},\"position\":{pos:.1},\"duration\":{dur:.1}}}"
        );
        out
    }
}

pub fn extract_jam_code_arg(input: &str) -> Option<String> {
    if input.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    let input = input.trim().to_ascii_uppercase();
    if input.chars().any(char::is_whitespace) {
        return None;
    }
    let code = if let Some(path) = input.strip_prefix("FLYPLAYER://JAM/") {
        let path = path.split('?').next()?;
        path.strip_suffix('/').unwrap_or(path)
    } else if let Some(url) = input
        .strip_prefix("HTTPS://")
        .or_else(|| input.strip_prefix("HTTP://"))
    {
        let (location, fragment) = url.split_once('#')?;
        let path_part = location.split('?').next()?;
        let (host, _) = path_part.split_once('/')?;
        if host.is_empty() || !(path_part.ends_with("/JAM") || path_part.ends_with("/JAM.HTML")) {
            return None;
        }
        fragment
    } else {
        &input
    };
    let suffix = code.strip_prefix("FPJAM-").unwrap_or(code);
    if !(8..=32).contains(&suffix.len()) || !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(format!("FPJAM-{suffix}"))
}

fn join_jam_action(input: &str) -> CliAction {
    match extract_jam_code_arg(input) {
        Some(code) => CliAction::JoinJam(code),
        None => CliAction::Error("Invalid jam code or link.".into()),
    }
}

pub fn parse_cli_args<I, S>(args: I) -> CliAction
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return CliAction::RunApp;
    };
    let arg = first.as_ref();
    if let Some(second) = iter.next() {
        if arg == "--join-jam" && iter.next().is_none() {
            return join_jam_action(second.as_ref());
        }
        return CliAction::Error(format!(
            "Unexpected extra arguments after '{arg}'. Run `flyplayer --help` for usage."
        ));
    }
    if let Some(value) = arg.strip_prefix("--join-jam=") {
        return join_jam_action(value);
    }
    match arg {
        "--join-jam" => CliAction::Error("--join-jam requires a code or link.".into()),
        "--show" => CliAction::Remote(RemoteRequest::Command(MediaCommand::Activate)),
        "--toggle" => CliAction::Remote(RemoteRequest::Command(MediaCommand::Toggle)),
        "--play" => CliAction::Remote(RemoteRequest::Command(MediaCommand::Play)),
        "--pause" => CliAction::Remote(RemoteRequest::Command(MediaCommand::Pause)),
        "--next" => CliAction::Remote(RemoteRequest::Command(MediaCommand::Next)),
        "--prev" | "--previous" => {
            CliAction::Remote(RemoteRequest::Command(MediaCommand::Previous))
        }
        "--stop" => CliAction::Remote(RemoteRequest::Command(MediaCommand::Stop)),
        "--status" => CliAction::Remote(RemoteRequest::Status),
        "--help" | "-h" => CliAction::PrintHelp,
        "--version" | "-V" => CliAction::PrintVersion,
        other => {
            let link = other.trim().to_ascii_lowercase();
            if link.starts_with("flyplayer://jam/")
                || ((link.starts_with("http://") || link.starts_with("https://"))
                    && (link.contains("/jam#") || link.contains("/jam.html#")))
            {
                return join_jam_action(other);
            }
            CliAction::Error(format!(
                "Unknown option '{other}'. Run `flyplayer --help` for usage."
            ))
        }
    }
}

pub fn help_text() -> &'static str {
    concat!(
        "FlyPlayer ",
        env!("CARGO_PKG_VERSION"),
        "\n\n",
        "Usage:\n",
        "  flyplayer              Launch the FlyPlayer GUI\n",
        "  flyplayer --show       Show the running window\n",
        "  flyplayer --toggle     Toggle play/pause on a running instance\n",
        "  flyplayer --play       Resume playback\n",
        "  flyplayer --pause      Pause playback\n",
        "  flyplayer --next       Skip to next track\n",
        "  flyplayer --prev       Go to previous track\n",
        "  flyplayer --stop       Stop playback\n",
        "  flyplayer --status     Print current playback status as single-line JSON\n",
        "  flyplayer --join-jam <code|link>  Join a Jam room\n",
        "  flyplayer flyplayer://jam/<code>  Open a Jam invitation\n",
        "  flyplayer --version    Print version\n",
        "  flyplayer --help       Show this help\n",
    )
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::fs::{self, Permissions};
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    const IO_TIMEOUT: Duration = Duration::from_secs(2);
    const SERVER_IO_TIMEOUT: Duration = Duration::from_millis(500);
    const MAX_CMD_BYTES: usize = 256;

    struct WakePipe {
        read: OwnedFd,
        write: OwnedFd,
    }

    impl WakePipe {
        fn new() -> io::Result<Self> {
            let mut fds = [-1; 2];
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe {
                Self {
                    read: OwnedFd::from_raw_fd(fds[0]),
                    write: OwnedFd::from_raw_fd(fds[1]),
                }
            })
        }

        fn signal(&self) {
            loop {
                let res = unsafe { libc::write(self.write.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
                if res >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    return;
                }
            }
        }
    }

    pub fn socket_path() -> PathBuf {
        let config = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty());
        let default = std::env::home_dir().map(|home| home.join(".config"));
        let suffix = profile_suffix(config.as_deref().map(Path::new), default.as_deref());
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            return PathBuf::from(runtime).join(format!("flyplayer{suffix}.sock"));
        }
        let uid = unsafe { libc::getuid() };
        PathBuf::from(format!("/tmp/flyplayer-{uid}{suffix}.sock"))
    }

    fn profile_suffix(config: Option<&Path>, default: Option<&Path>) -> String {
        use std::os::unix::ffi::OsStrExt;
        match config.filter(|config| config.is_absolute() && Some(*config) != default) {
            None => String::new(),
            Some(config) => {
                let normalized: PathBuf = config.components().collect();
                let hash = normalized
                    .as_os_str()
                    .as_bytes()
                    .iter()
                    .fold(0xcbf29ce484222325u64, |hash, byte| {
                        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
                    });
                format!("-{hash:016x}")
            }
        }
    }

    pub fn acquire_instance() -> std::io::Result<Option<fs::File>> {
        acquire_instance_at(&socket_path().with_extension("sock.lock"))
    }

    fn acquire_instance_at(path: &Path) -> std::io::Result<Option<fs::File>> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            Ok(Some(file))
        } else {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }

    #[test]
    fn profile_socket_suffix_is_stable_and_isolated() {
        let default = Path::new("/home/user/.config");
        assert_eq!(profile_suffix(None, Some(default)), "");
        assert_eq!(profile_suffix(Some(default), Some(default)), "");
        let first = profile_suffix(Some(Path::new("/tmp/profile-a")), Some(default));
        assert_eq!(first.len(), 17);
        assert_eq!(profile_suffix(Some(Path::new("relative")), Some(default)), "");
        assert_eq!(first, profile_suffix(Some(Path::new("/tmp/./profile-a/")), None));
        assert_eq!(
            first,
            profile_suffix(Some(Path::new("/tmp/profile-a")), Some(default))
        );
        assert_ne!(
            first,
            profile_suffix(Some(Path::new("/tmp/profile-b")), Some(default))
        );
    }

    #[test]
    fn instance_lock_is_exclusive_and_released_on_drop() {
        let path =
            std::env::temp_dir().join(format!("flyplayer-instance-{}.lock", std::process::id()));
        let first = acquire_instance_at(&path).unwrap().unwrap();
        assert!(acquire_instance_at(&path).unwrap().is_none());
        drop(first);
        let second = acquire_instance_at(&path).unwrap().unwrap();
        assert!(acquire_instance_at(&path).unwrap().is_none());
        drop(second);
        fs::remove_file(path).unwrap();
    }

    fn request_wire_str(req: RemoteRequest) -> String {
        match req {
            RemoteRequest::JoinJam(code) | RemoteRequest::Command(MediaCommand::JoinJam(code)) => {
                return format!("join-jam {code}");
            }
            RemoteRequest::Command(MediaCommand::SetVolume(value)) => return format!("volume {value}"),
            RemoteRequest::Command(MediaCommand::Activate) => "show",
            RemoteRequest::Command(MediaCommand::Toggle) => "toggle",
            RemoteRequest::Command(MediaCommand::Play) => "play",
            RemoteRequest::Command(MediaCommand::Pause) => "pause",
            RemoteRequest::Command(MediaCommand::Next) => "next",
            RemoteRequest::Command(MediaCommand::Previous) => "prev",
            RemoteRequest::Command(MediaCommand::Stop) => "stop",
            RemoteRequest::Status => "status",
        }
        .to_owned()
    }

    pub fn send_request_to(path: &Path, req: RemoteRequest) -> Result<String, String> {
        let cmd = request_wire_str(req);
        if cmd.contains(['\r', '\n']) || cmd.len() >= MAX_CMD_BYTES {
            return Err("invalid jam code".into());
        }
        let mut stream = UnixStream::connect(path).map_err(|err| {
            format!(
                "Could not connect to running FlyPlayer instance ({}): {err}",
                path.display()
            )
        })?;
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

        writeln!(stream, "{cmd}").map_err(|err| format!("Failed to send command: {err}"))?;

        let mut line = String::new();
        let mut reader = BufReader::new(stream).take(64 * 1024);
        reader
            .read_line(&mut line)
            .map_err(|err| format!("Failed to read response: {err}"))?;
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            return Err("Empty response from FlyPlayer".into());
        }
        if let Some(err_msg) = trimmed.strip_prefix("err:") {
            return Err(err_msg.trim().to_string());
        }
        Ok(trimmed)
    }

    pub fn try_send_join_jam(code: &str) -> Result<(), String> {
        send_request_to(&socket_path(), RemoteRequest::JoinJam(code.to_string())).map(|_| ())
    }

    pub fn run_cli_remote(req: RemoteRequest) -> i32 {
        let path = socket_path();
        let print_status = matches!(req, RemoteRequest::Status);
        match send_request_to(&path, req) {
            Ok(resp) => {
                if print_status {
                    println!("{resp}");
                }
                0
            }
            Err(err) => {
                eprintln!("{err}");
                1
            }
        }
    }

    struct SocketPath {
        path: PathBuf,
        identity: (u64, u64),
    }

    impl SocketPath {
        fn identity(path: &Path) -> io::Result<(u64, u64)> {
            let meta = fs::symlink_metadata(path)?;
            if !meta.file_type().is_socket() {
                return Err(io::Error::other("Remote endpoint is not a socket"));
            }
            Ok((meta.dev(), meta.ino()))
        }

        fn unlink_if_same(path: &Path, identity: (u64, u64)) {
            if Self::identity(path).ok() == Some(identity) {
                let _ = fs::remove_file(path);
            }
        }
    }

    impl Drop for SocketPath {
        fn drop(&mut self) {
            Self::unlink_if_same(&self.path, self.identity);
        }
    }

    pub struct RemoteServer {
        path: Option<SocketPath>,
        shutdown: Arc<AtomicBool>,
        wake: Option<Arc<WakePipe>>,
        worker: Option<JoinHandle<()>>,
    }

    impl RemoteServer {
        pub fn start<F>(status: Arc<Mutex<RemoteStatus>>, on_command: F) -> Self
        where
            F: Fn(MediaCommand) + Send + Sync + 'static,
        {
            Self::start_at(socket_path(), status, on_command)
        }

        pub(crate) fn start_at<F>(
            path: PathBuf,
            status: Arc<Mutex<RemoteStatus>>,
            on_command: F,
        ) -> Self
        where
            F: Fn(MediaCommand) + Send + Sync + 'static,
        {
            let noop = || Self {
                path: None,
                shutdown: Arc::new(AtomicBool::new(true)),
                wake: None,
                worker: None,
            };
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            match SocketPath::identity(&path) {
                Ok(identity) => match UnixStream::connect(&path) {
                    Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
                        SocketPath::unlink_if_same(&path, identity);
                    }
                    _ => return noop(),
                },
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return noop(),
            }

            let Ok(listener) = UnixListener::bind(&path) else {
                return noop();
            };
            let Ok(identity) = SocketPath::identity(&path) else {
                return noop();
            };
            let path = SocketPath { path, identity };
            if fs::set_permissions(&path.path, Permissions::from_mode(0o600)).is_err()
                || listener.set_nonblocking(true).is_err()
            {
                return noop();
            }
            let Ok(wake) = WakePipe::new().map(Arc::new) else {
                return noop();
            };

            let shutdown = Arc::new(AtomicBool::new(false));
            let worker_shutdown = Arc::clone(&shutdown);
            let worker_wake = Arc::clone(&wake);
            let on_command: Arc<dyn Fn(MediaCommand) + Send + Sync> = Arc::new(on_command);

            match thread::Builder::new()
                .name("cli-remote".into())
                .stack_size(128 * 1024)
                .spawn(move || loop {
                    if worker_shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let mut fds = [
                        libc::pollfd {
                            fd: listener.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: worker_wake.read.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                    if rc < 0 {
                        if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if fds[1].revents != 0 || worker_shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    if fds[0].revents == 0 {
                        continue;
                    }
                    loop {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let _ = stream.set_nonblocking(false);
                                handle_client(stream, &status, &*on_command);
                                if worker_shutdown.load(Ordering::Acquire) {
                                    return;
                                }
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(_) => return,
                        }
                    }
                }) {
                Ok(worker) => Self {
                    path: Some(path),
                    shutdown,
                    wake: Some(wake),
                    worker: Some(worker),
                },
                Err(_) => noop(),
            }
        }

        pub fn shutdown(&mut self) {
            self.shutdown.store(true, Ordering::Release);
            if let Some(wake) = self.wake.as_ref() {
                wake.signal();
            }
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            self.wake = None;
            self.path = None;
        }
    }

    impl Drop for RemoteServer {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    fn handle_client(
        mut stream: UnixStream,
        status: &Arc<Mutex<RemoteStatus>>,
        on_command: &(dyn Fn(MediaCommand) + Send + Sync),
    ) {
        let _ = stream.set_read_timeout(Some(SERVER_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(SERVER_IO_TIMEOUT));

        let mut line = String::new();
        {
            let mut reader = BufReader::new(&stream).take(MAX_CMD_BYTES as u64);
            if reader.read_line(&mut line).is_err() {
                return;
            }
        }
        let cmd = line.strip_suffix('\n').unwrap_or(&line);
        let cmd = cmd.strip_suffix('\r').unwrap_or(cmd).trim_start();
        if let Some(arg) = cmd.strip_prefix("join-jam ") {
            let code = extract_jam_code_arg(arg)
                .filter(|_| line.len() < MAX_CMD_BYTES || line.ends_with('\n'));
            let reply = if let Some(code) = code {
                on_command(MediaCommand::JoinJam(code));
                "ok\n"
            } else {
                "err: invalid jam code\n"
            };
            let _ = stream.write_all(reply.as_bytes());
            return;
        }
        let cmd = cmd.trim_end();
        let reply = match cmd {
            value if value.starts_with("volume ") => match value[7..].parse::<u8>() {
                Ok(percent @ 0..=100) => {
                    on_command(MediaCommand::SetVolume(percent));
                    "ok\n".to_string()
                }
                _ => "err: invalid volume\n".to_string(),
            },
            "join-jam" => "err: invalid jam code\n".to_string(),
            "status" => {
                let json = status
                    .lock()
                    .map(|guard| guard.to_compact_json())
                    .unwrap_or_else(|e| e.into_inner().to_compact_json());
                format!("{json}\n")
            }
            "show" => {
                on_command(MediaCommand::Activate);
                "ok\n".to_string()
            }
            "toggle" => {
                on_command(MediaCommand::Toggle);
                "ok\n".to_string()
            }
            "play" => {
                on_command(MediaCommand::Play);
                "ok\n".to_string()
            }
            "pause" => {
                on_command(MediaCommand::Pause);
                "ok\n".to_string()
            }
            "next" => {
                on_command(MediaCommand::Next);
                "ok\n".to_string()
            }
            "prev" | "previous" => {
                on_command(MediaCommand::Previous);
                "ok\n".to_string()
            }
            "stop" => {
                on_command(MediaCommand::Stop);
                "ok\n".to_string()
            }
            _ => "err: unknown command\n".to_string(),
        };
        let _ = stream.write_all(reply.as_bytes());
    }
}

#[cfg(any(windows, test))]
fn activation_code(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    extract_jam_code_arg(text).filter(|code| code == text)
}

#[cfg(windows)]
pub mod activation {
    use super::{activation_code, MediaCommand};
    use std::cell::OnceCell;
    use std::fs::{self, File, TryLockError};
    use std::io;
    use std::path::PathBuf;
    use std::time::Duration;

    type Handle = *mut std::ffi::c_void;
    const HWND_MESSAGE: isize = -3;
    const WM_COPYDATA: u32 = 0x004a;
    const SMTO_ABORTIFHUNG: u32 = 2;
    const TAG: usize = 0x46504a4d;
    const STATIC: [u16; 7] = [83, 84, 65, 84, 73, 67, 0];

    #[repr(C)]
    struct CopyData {
        tag: usize,
        len: u32,
        bytes: *const u8,
    }

    type Proc = unsafe extern "system" fn(isize, u32, usize, isize, usize, usize) -> isize;
    #[link(name = "user32")]
    extern "system" {
        fn CreateWindowExW(
            ex: u32,
            class: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: Handle,
            menu: Handle,
            instance: Handle,
            param: Handle,
        ) -> Handle;
        fn DestroyWindow(hwnd: Handle) -> i32;
        fn FindWindowExW(
            parent: isize,
            after: isize,
            class: *const u16,
            title: *const u16,
        ) -> isize;
        fn SendMessageTimeoutW(
            hwnd: isize,
            msg: u32,
            wp: usize,
            lp: isize,
            flags: u32,
            timeout: u32,
            reply: *mut usize,
        ) -> isize;
    }
    #[link(name = "comctl32")]
    extern "system" {
        fn SetWindowSubclass(hwnd: isize, proc: Proc, id: usize, data: usize) -> i32;
        fn DefSubclassProc(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize;
    }

    thread_local! {
        static DISPATCH: OnceCell<Box<dyn Fn(MediaCommand)>> = OnceCell::new();
    }

    unsafe extern "system" fn receive(
        hwnd: isize,
        msg: u32,
        wp: usize,
        lp: isize,
        _: usize,
        _: usize,
    ) -> isize {
        if msg != WM_COPYDATA {
            return DefSubclassProc(hwnd, msg, wp, lp);
        }
        // Windows provides this buffer only for the duration of WM_COPYDATA.
        let Some(data) = (lp as *const CopyData).as_ref() else {
            return 0;
        };
        if data.tag != TAG || data.len > 38 || data.bytes.is_null() {
            return 0;
        }
        let bytes = std::slice::from_raw_parts(data.bytes, data.len as usize);
        let command = if bytes == b"show" {
            MediaCommand::Activate
        } else if let Some(code) = activation_code(bytes) {
            MediaCommand::JoinJam(code)
        } else {
            return 0;
        };
        DISPATCH.with(|slot| match slot.get() {
            Some(send) => {
                send(command);
                1
            }
            None => 0,
        })
    }

    pub struct Instance {
        _lock: File,
        title: Vec<u16>,
        hwnd: isize,
    }

    impl Instance {
        // Claim before loading any mutable state. The OS releases the lock on process exit.
        pub fn claim(code: Option<&str>) -> io::Result<Option<Self>> {
            let profile = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .ok_or_else(|| io::Error::other("Missing LOCALAPPDATA"))?;
            Self::claim_in(&profile.join("FlyPlayer"), code)
        }

        fn claim_in(dir: &std::path::Path, code: Option<&str>) -> io::Result<Option<Self>> {
            fs::create_dir_all(dir)?;
            let lock = File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join(".instance.lock"))?;
            let title: Vec<u16> = format!("FlyPlayer activation {}\0", dir.display())
                .encode_utf16()
                .collect();
            match lock.try_lock() {
                Ok(()) => {
                    return Ok(Some(Self {
                        _lock: lock,
                        title,
                        hwnd: 0,
                    }))
                }
                Err(TryLockError::Error(err)) => return Err(err),
                Err(TryLockError::WouldBlock) => {}
            }
            let bytes = code.unwrap_or("show").as_bytes();
            let data = CopyData {
                tag: TAG,
                len: bytes.len() as u32,
                bytes: bytes.as_ptr(),
            };
            // Only a secondary launch can wait, while the first instance initializes Slint.
            for _ in 0..60 {
                let hwnd =
                    unsafe { FindWindowExW(HWND_MESSAGE, 0, STATIC.as_ptr(), title.as_ptr()) };
                if hwnd != 0 {
                    let mut reply = 0;
                    let sent = unsafe {
                        SendMessageTimeoutW(
                            hwnd,
                            WM_COPYDATA,
                            0,
                            &data as *const _ as isize,
                            SMTO_ABORTIFHUNG,
                            2000,
                            &mut reply,
                        )
                    };
                    if sent == 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if reply == 1 {
                        return Ok(None);
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(io::Error::other("FlyPlayer activation timed out"))
        }

        // The normal GUI thread dispatches messages for this invisible window too.
        pub fn listen(&mut self, send: impl Fn(MediaCommand) + 'static) -> io::Result<()> {
            DISPATCH.with(|slot| {
                let _ = slot.set(Box::new(send));
            });
            self.hwnd = unsafe {
                CreateWindowExW(
                    0,
                    STATIC.as_ptr(),
                    self.title.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE as Handle,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ) as isize
            };
            if self.hwnd == 0 || unsafe { SetWindowSubclass(self.hwnd, receive, 1, 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    #[test]
    fn forwards_jam_and_plain_activation_to_profile_owner() {
        let dir = std::env::temp_dir().join(format!("fp-activation-{}", std::process::id()));
        let mut owner = Instance::claim_in(&dir, None).unwrap().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        owner
            .listen(move |cmd| {
                let _ = tx.send(cmd);
            })
            .unwrap();
        let code = "FPJAM-ABCD1234";
        assert!(Instance::claim_in(&dir, Some(code)).unwrap().is_none());
        assert_eq!(rx.try_recv().unwrap(), MediaCommand::JoinJam(code.into()));
        assert!(Instance::claim_in(&dir, None).unwrap().is_none());
        assert_eq!(rx.try_recv().unwrap(), MediaCommand::Activate);
        drop(owner);
        assert!(Instance::claim_in(&dir, None).unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    impl Drop for Instance {
        fn drop(&mut self) {
            if self.hwnd != 0 {
                unsafe {
                    DestroyWindow(self.hwnd as Handle);
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::*;

    #[cfg(not(windows))]
    pub fn try_send_join_jam(_code: &str) -> Result<(), String> {
        Err("CLI remote control is supported on Linux.".into())
    }

    pub fn run_cli_remote(_req: RemoteRequest) -> i32 {
        #[cfg(windows)]
        if _req == RemoteRequest::Command(MediaCommand::Activate) {
            return match super::activation::Instance::claim(None) {
                Ok(None) => 0,
                _ => {
                    eprintln!("No running FlyPlayer instance.");
                    1
                }
            };
        }
        eprintln!("CLI remote control is supported on Linux.");
        1
    }

    pub struct RemoteServer;

    impl RemoteServer {
        pub fn start<F>(_status: Arc<Mutex<RemoteStatus>>, _on_command: F) -> Self
        where
            F: Fn(MediaCommand) + Send + Sync + 'static,
        {
            Self
        }

        pub fn shutdown(&mut self) {}
    }
}

#[cfg(not(windows))]
pub use imp::try_send_join_jam;
#[cfg(target_os = "linux")]
pub use imp::{acquire_instance, send_request_to, socket_path};
pub use imp::{run_cli_remote, RemoteServer};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_accepts_only_canonical_jam_codes() {
        assert_eq!(
            activation_code(b"FPJAM-12345678").as_deref(),
            Some("FPJAM-12345678")
        );
        for input in [
            &b"abcdefgh"[..],
            b"flyplayer://jam/abcdefgh",
            b"FPJAM-12345678\0",
            b"FPJAM-12345678\n",
            b"\xff",
        ] {
            assert!(activation_code(input).is_none());
        }
    }

    #[test]
    fn normalizes_jam_codes_and_links() {
        for input in [
            "FPJAM-ABCD1234",
            "  fpjam-abcd1234  ",
            "aBcD1234",
            "flyplayer://jam/fpjam-abcd1234",
            "FlyPlayer://JAM/abcd1234/?from=share",
            "https://flyster67.github.io/FlyPlayer/jam#FPJAM-ABCD1234",
            "HTTPS://example.org/Jam.HTML#abcd1234",
            "http://example.org/jam#abcd1234",
        ] {
            assert_eq!(
                extract_jam_code_arg(input).as_deref(),
                Some("FPJAM-ABCD1234"),
                "{input:?}"
            );
        }
        assert_eq!(
            extract_jam_code_arg(&"a".repeat(32)),
            Some(format!("FPJAM-{}", "A".repeat(32)))
        );
    }

    #[test]
    fn rejects_invalid_jam_codes_and_links() {
        for input in [
            "",
            "   ",
            "FPJAM-",
            "1234567",
            &"a".repeat(33),
            "FPJAM-1234 5678",
            "abcd1234\n",
            "\rabcd1234",
            "abcd\t1234",
            "abcd\x001234",
            "abcd1234\x7f",
            "abcd123!",
            "abcd123é",
            "flyplayer://jam/abcd1234/extra",
            "flyplayer://jam/abcd1234?x=\n",
            "https:///jam#abcd1234",
            "https://example.org/other#abcd1234",
            "https://example.org/jam#abcd1234?x=1",
            "ftp://example.org/jam#abcd1234",
        ] {
            assert_eq!(extract_jam_code_arg(input), None, "{input:?}");
        }
    }

    #[test]
    fn parses_join_jam_flags_and_positional_links() {
        let expected = CliAction::JoinJam("FPJAM-ABCD1234".into());
        assert_eq!(parse_cli_args(["--join-jam", "abcd1234"]), expected);
        for arg in [
            "--join-jam=fpjam-abcd1234",
            "--join-jam=flyplayer://jam/abcd1234",
            "FlyPlayer://Jam/abcd1234",
            "https://example.org/jam#abcd1234",
            "HTTP://example.org/JAM.HTML#FPJAM-ABCD1234",
        ] {
            assert_eq!(parse_cli_args([arg]), expected);
        }
        assert_eq!(
            extract_jam_code_arg(
                "https://flyster67.github.io/FlyPlayer/jam?ref=discord#fpjam-abcd1234"
            ),
            Some("FPJAM-ABCD1234".into())
        );
        for args in [
            &["--join-jam"][..],
            &["--join-jam="],
            &["--join-jam=bad"],
            &["--join-jam", "bad"],
            &["--join-jam", "abcd1234", "extra"],
            &["--join-jam=abcd1234", "extra"],
            &["--status", "abcd1234"],
            &["flyplayer://jam/abcd1234", "extra"],
            &["flyplayer://jam/bad"],
            &["https://example.org/jam#"],
            &["abcd1234"],
            &["FPJAM-ABCD1234"],
        ] {
            assert!(
                matches!(parse_cli_args(args), CliAction::Error(_)),
                "{args:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unix_socket_join_jam_roundtrip() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;
        use std::process::Command;
        use std::sync::mpsc;
        use std::time::Duration;

        // Give the helper a private runtime directory without changing other tests' environment.
        if std::env::var_os("FLYPLAYER_TEST_JAM_CLIENT").is_some() {
            try_send_join_jam("fpjam-87654321").unwrap();
            return;
        }
        let dir = std::env::temp_dir().join(format!("flyplayer_jam_{}", std::process::id()));
        let path = dir.join("flyplayer.sock");
        let (tx, rx) = mpsc::channel();
        let mut server = RemoteServer::start_at(path.clone(), Arc::default(), move |cmd| {
            tx.send(cmd).unwrap();
        });
        let link = format!("https://example.org/{}/jam#abcd1234", "a".repeat(110));
        assert_eq!(
            imp::send_request_to(&path, RemoteRequest::JoinJam(link)).unwrap(),
            "ok"
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            MediaCommand::JoinJam("FPJAM-ABCD1234".into())
        );
        let result = Command::new(std::env::current_exe().unwrap())
            .arg("unix_socket_join_jam_roundtrip")
            .env("FLYPLAYER_TEST_JAM_CLIENT", "1")
            .env_remove("XDG_CONFIG_HOME")
            .env("XDG_RUNTIME_DIR", &dir)
            .status()
            .unwrap();
        assert!(result.success());
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            MediaCommand::JoinJam("FPJAM-87654321".into())
        );
        for wire in ["join-jam bad\n", "join-jam \n", "join-jam abcd1234\t\n"] {
            let mut stream = UnixStream::connect(&path).unwrap();
            stream.write_all(wire.as_bytes()).unwrap();
            let mut reply = String::new();
            BufReader::new(stream).read_line(&mut reply).unwrap();
            assert_eq!(reply, "err: invalid jam code\n");
        }
        assert!(rx.try_recv().is_err());
        server.shutdown();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn parses_cli_flags_and_errors() {
        assert_eq!(parse_cli_args::<[&str; 0], &str>([]), CliAction::RunApp);
        assert_eq!(
            parse_cli_args(["--show"]),
            CliAction::Remote(RemoteRequest::Command(MediaCommand::Activate))
        );
        assert!(matches!(
            parse_cli_args(["--show", "extra"]),
            CliAction::Error(_)
        ));
        assert!(help_text().contains("--show"));
        assert_eq!(
            parse_cli_args(["--toggle"]),
            CliAction::Remote(RemoteRequest::Command(MediaCommand::Toggle))
        );
        assert_eq!(
            parse_cli_args(["--play"]),
            CliAction::Remote(RemoteRequest::Command(MediaCommand::Play))
        );
        assert_eq!(
            parse_cli_args(["--pause"]),
            CliAction::Remote(RemoteRequest::Command(MediaCommand::Pause))
        );
        assert_eq!(
            parse_cli_args(["--next"]),
            CliAction::Remote(RemoteRequest::Command(MediaCommand::Next))
        );
        assert_eq!(
            parse_cli_args(["--prev"]),
            CliAction::Remote(RemoteRequest::Command(MediaCommand::Previous))
        );
        assert_eq!(
            parse_cli_args(["--stop"]),
            CliAction::Remote(RemoteRequest::Command(MediaCommand::Stop))
        );
        assert_eq!(
            parse_cli_args(["--status"]),
            CliAction::Remote(RemoteRequest::Status)
        );
        assert_eq!(parse_cli_args(["--help"]), CliAction::PrintHelp);
        assert_eq!(parse_cli_args(["-h"]), CliAction::PrintHelp);
        assert_eq!(parse_cli_args(["--version"]), CliAction::PrintVersion);
        assert_eq!(parse_cli_args(["-V"]), CliAction::PrintVersion);
        assert!(matches!(parse_cli_args(["--bogus"]), CliAction::Error(_)));
        assert!(matches!(
            parse_cli_args(["--toggle", "--next"]),
            CliAction::Error(_)
        ));
    }

    #[test]
    fn status_serializes_compact_single_line_json_with_clamping_and_escaping() {
        let st = RemoteStatus {
            status: "Playing",
            title: "Song \"One\" — שיר".into(),
            artist: "Artist\\Name".into(),
            source: "YouTube".into(),
            position: 12.34,
            duration: 180.05,
        };
        let line = st.to_compact_json();
        assert!(!line.contains('\n'));
        let parsed: serde_json::Value = serde_json::from_str(&line).expect("valid JSON");
        assert_eq!(parsed["status"], "Playing");
        assert_eq!(parsed["title"], "Song \"One\" — שיר");
        assert_eq!(parsed["artist"], "Artist\\Name");
        assert_eq!(parsed["source"], "YouTube");
        assert_eq!(parsed["position"], 12.3);
        assert_eq!(parsed["duration"], 180.1);

        let bad = RemoteStatus {
            status: "Stopped",
            title: String::new(),
            artist: String::new(),
            source: String::new(),
            position: f64::NAN,
            duration: -5.0,
        };
        let bad_parsed: serde_json::Value =
            serde_json::from_str(&bad.to_compact_json()).expect("valid JSON");
        assert_eq!(bad_parsed["status"], "Stopped");
        assert_eq!(bad_parsed["position"], 0.0);
        assert_eq!(bad_parsed["duration"], 0.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unix_socket_roundtrip_status_commands_stale_cleanup_and_shutdown() {
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        let dir =
            std::env::temp_dir().join(format!("flyplayer_remote_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("flyplayer.sock");

        // Create a stale socket file (bound and immediately dropped without unlink).
        {
            let _stale = UnixListener::bind(&sock_path).unwrap();
        }
        assert!(sock_path.exists());

        let status = Arc::new(Mutex::new(RemoteStatus {
            status: "Paused",
            title: "Nightcall".into(),
            artist: "Kavinsky".into(),
            source: "Local".into(),
            position: 42.5,
            duration: 258.0,
        }));
        let (tx, rx) = mpsc::channel();
        let mut server =
            RemoteServer::start_at(sock_path.clone(), Arc::clone(&status), move |cmd| {
                let _ = tx.send(cmd);
            });

        let json_line = imp::send_request_to(&sock_path, RemoteRequest::Status).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json_line).unwrap();
        assert_eq!(v["status"], "Paused");
        assert_eq!(v["title"], "Nightcall");
        assert_eq!(v["position"], 42.5);

        for (req, expected) in [
            (
                RemoteRequest::Command(MediaCommand::Activate),
                MediaCommand::Activate,
            ),
            (
                RemoteRequest::Command(MediaCommand::Toggle),
                MediaCommand::Toggle,
            ),
            (
                RemoteRequest::Command(MediaCommand::Play),
                MediaCommand::Play,
            ),
            (
                RemoteRequest::Command(MediaCommand::Pause),
                MediaCommand::Pause,
            ),
            (
                RemoteRequest::Command(MediaCommand::Next),
                MediaCommand::Next,
            ),
            (
                RemoteRequest::Command(MediaCommand::Previous),
                MediaCommand::Previous,
            ),
            (
                RemoteRequest::Command(MediaCommand::Stop),
                MediaCommand::Stop,
            ),
        ] {
            assert_eq!(imp::send_request_to(&sock_path, req).unwrap(), "ok");
            assert_eq!(
                rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap(),
                expected
            );
        }

        server.shutdown();
        assert!(!sock_path.exists(), "socket must be removed on shutdown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_and_shutdown_preserve_foreign_endpoints() {
        use std::fs;
        use std::os::unix::{fs::symlink, net::UnixListener};
        let dir =
            std::env::temp_dir().join(format!("flyplayer_remote_foreign_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("flyplayer.sock");
        let start = || {
            RemoteServer::start_at(
                path.clone(),
                Arc::new(Mutex::new(RemoteStatus::default())),
                |_| {},
            )
        };
        fs::write(&path, "keep").unwrap();
        drop(start());
        assert_eq!(fs::read(&path).unwrap(), b"keep");
        fs::remove_file(&path).unwrap();
        let other = dir.join("other.sock");
        drop(UnixListener::bind(&other).unwrap());
        symlink(&other, &path).unwrap();
        drop(start());
        assert!(path.is_symlink());
        fs::remove_file(&path).unwrap();
        let server = start();
        fs::remove_file(&path).unwrap();
        fs::rename(&other, &path).unwrap();
        drop(server);
        assert!(path.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shutdown_returns_promptly_after_external_socket_unlink() {
        let dir =
            std::env::temp_dir().join(format!("flyplayer_remote_unlink_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("flyplayer.sock");

        let status = Arc::new(Mutex::new(RemoteStatus::default()));
        let mut server = RemoteServer::start_at(sock_path.clone(), status, |_| {});
        assert!(sock_path.exists());
        std::fs::remove_file(&sock_path).unwrap();
        let start = std::time::Instant::now();
        server.shutdown();
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
