//! Unix-socket CLI remote control (`flyplayer --toggle|--next|--prev|--status`).
//!
//! On Linux, binds a `UnixListener` at `$XDG_RUNTIME_DIR/flyplayer.sock`
//! (falling back to `/tmp/flyplayer-<uid>.sock`) on a single 128 KiB thread
//! using blocking `accept()` for 0.00% idle CPU.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCommand {
    Toggle,
    Play,
    Pause,
    Next,
    Previous,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteRequest {
    Command(MediaCommand),
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    RunApp,
    Remote(RemoteRequest),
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

fn clamp_tenths(val: f64) -> f64 {
    if !val.is_finite() || val <= 0.0 {
        0.0
    } else {
        (val * 10.0).round() / 10.0
    }
}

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
    if iter.next().is_some() {
        return CliAction::Error(format!(
            "Unexpected extra arguments after '{arg}'. Run `flyplayer --help` for usage."
        ));
    }
    match arg {
        "--toggle" => CliAction::Remote(RemoteRequest::Command(MediaCommand::Toggle)),
        "--play" => CliAction::Remote(RemoteRequest::Command(MediaCommand::Play)),
        "--pause" => CliAction::Remote(RemoteRequest::Command(MediaCommand::Pause)),
        "--next" => CliAction::Remote(RemoteRequest::Command(MediaCommand::Next)),
        "--prev" | "--previous" => CliAction::Remote(RemoteRequest::Command(MediaCommand::Previous)),
        "--stop" => CliAction::Remote(RemoteRequest::Command(MediaCommand::Stop)),
        "--status" => CliAction::Remote(RemoteRequest::Status),
        "--help" | "-h" => CliAction::PrintHelp,
        "--version" | "-V" => CliAction::PrintVersion,
        other => CliAction::Error(format!(
            "Unknown option '{other}'. Run `flyplayer --help` for usage."
        )),
    }
}

pub fn help_text() -> &'static str {
    concat!(
        "FlyPlayer ",
        env!("CARGO_PKG_VERSION"),
        "\n\n",
        "Usage:\n",
        "  flyplayer              Launch the FlyPlayer GUI\n",
        "  flyplayer --toggle     Toggle play/pause on a running instance\n",
        "  flyplayer --play       Resume playback\n",
        "  flyplayer --pause      Pause playback\n",
        "  flyplayer --next       Skip to next track\n",
        "  flyplayer --prev       Go to previous track\n",
        "  flyplayer --stop       Stop playback\n",
        "  flyplayer --status     Print current playback status as single-line JSON\n",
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
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    const IO_TIMEOUT: Duration = Duration::from_secs(2);
    const SERVER_IO_TIMEOUT: Duration = Duration::from_millis(500);
    const MAX_CMD_BYTES: usize = 128;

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
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            return PathBuf::from(runtime).join("flyplayer.sock");
        }
        let uid = unsafe { libc::getuid() };
        PathBuf::from(format!("/tmp/flyplayer-{uid}.sock"))
    }

    fn request_wire_str(req: RemoteRequest) -> &'static str {
        match req {
            RemoteRequest::Command(MediaCommand::Toggle) => "toggle",
            RemoteRequest::Command(MediaCommand::Play) => "play",
            RemoteRequest::Command(MediaCommand::Pause) => "pause",
            RemoteRequest::Command(MediaCommand::Next) => "next",
            RemoteRequest::Command(MediaCommand::Previous) => "prev",
            RemoteRequest::Command(MediaCommand::Stop) => "stop",
            RemoteRequest::Status => "status",
        }
    }

    pub fn send_request_to(path: &Path, req: RemoteRequest) -> Result<String, String> {
        let mut stream = UnixStream::connect(path).map_err(|err| {
            format!(
                "Could not connect to running FlyPlayer instance ({}): {err}",
                path.display()
            )
        })?;
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

        let cmd = request_wire_str(req);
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

    pub fn run_cli_remote(req: RemoteRequest) -> i32 {
        let path = socket_path();
        match send_request_to(&path, req) {
            Ok(resp) => {
                if matches!(req, RemoteRequest::Status) {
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

    pub struct RemoteServer {
        path: Option<PathBuf>,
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
            if path.exists() {
                // Keep a live instance's socket intact; only unlink stale sockets.
                if let Ok(live) = UnixStream::connect(&path) {
                    drop(live);
                    return noop();
                }
                let _ = fs::remove_file(&path);
            }

            let Ok(listener) = UnixListener::bind(&path) else {
                return noop();
            };
            let _ = fs::set_permissions(&path, Permissions::from_mode(0o600));
            if listener.set_nonblocking(true).is_err() {
                let _ = fs::remove_file(&path);
                return noop();
            }
            let Ok(wake) = WakePipe::new().map(Arc::new) else {
                let _ = fs::remove_file(&path);
                return noop();
            };

            let shutdown = Arc::new(AtomicBool::new(false));
            let worker_shutdown = Arc::clone(&shutdown);
            let worker_wake = Arc::clone(&wake);
            let on_command: Arc<dyn Fn(MediaCommand) + Send + Sync> = Arc::new(on_command);

            match thread::Builder::new()
                .name("cli-remote".into())
                .stack_size(128 * 1024)
                .spawn(move || {
                    loop {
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
                    }
                }) {
                Ok(worker) => Self {
                    path: Some(path),
                    shutdown,
                    wake: Some(wake),
                    worker: Some(worker),
                },
                Err(_) => {
                    let _ = fs::remove_file(&path);
                    noop()
                }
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
            if let Some(path) = self.path.take() {
                let _ = fs::remove_file(&path);
            }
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
        let cmd = line.trim();
        let reply = match cmd {
            "status" => {
                let json = status
                    .lock()
                    .map(|guard| guard.to_compact_json())
                    .unwrap_or_else(|e| e.into_inner().to_compact_json());
                format!("{json}\n")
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

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::*;

    pub fn run_cli_remote(_req: RemoteRequest) -> i32 {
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

pub use imp::{run_cli_remote, RemoteServer};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_flags_and_errors() {
        assert_eq!(parse_cli_args::<[&str; 0], &str>([]), CliAction::RunApp);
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

        let dir = std::env::temp_dir().join(format!("flyplayer_remote_test_{}", std::process::id()));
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
        let mut server = RemoteServer::start_at(sock_path.clone(), Arc::clone(&status), move |cmd| {
            let _ = tx.send(cmd);
        });

        let json_line = imp::send_request_to(&sock_path, RemoteRequest::Status).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json_line).unwrap();
        assert_eq!(v["status"], "Paused");
        assert_eq!(v["title"], "Nightcall");
        assert_eq!(v["position"], 42.5);

        for (req, expected) in [
            (RemoteRequest::Command(MediaCommand::Toggle), MediaCommand::Toggle),
            (RemoteRequest::Command(MediaCommand::Play), MediaCommand::Play),
            (RemoteRequest::Command(MediaCommand::Pause), MediaCommand::Pause),
            (RemoteRequest::Command(MediaCommand::Next), MediaCommand::Next),
            (RemoteRequest::Command(MediaCommand::Previous), MediaCommand::Previous),
            (RemoteRequest::Command(MediaCommand::Stop), MediaCommand::Stop),
        ] {
            assert_eq!(imp::send_request_to(&sock_path, req).unwrap(), "ok");
            assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap(), expected);
        }

        server.shutdown();
        assert!(!sock_path.exists(), "socket must be removed on shutdown");
        let _ = std::fs::remove_dir_all(&dir);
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
