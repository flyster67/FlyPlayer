use std::collections::VecDeque;
use std::io::{self, Read};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const DEFAULT_STDERR_CAP: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StderrMode {
    /// Leave stderr as `Stdio::null()` (spawns ZERO extra threads).
    Null,
    /// Leave stderr as `Stdio::piped()` for `take_stderr()` (spawns ZERO extra threads).
    ManualPipe,
    /// Pipe stderr and spawn ONE 128 KiB drainer retaining leading bytes.
    Head(usize),
    /// Pipe stderr and spawn ONE 128 KiB drainer retaining trailing bytes.
    #[allow(dead_code)]
    Tail(usize),
}

pub fn configure_command(cmd: &mut Command) {
    crate::types::hide_window(cmd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
}

#[cfg(unix)]
static TERMINATING_GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub fn finish_cancellations() {
    #[cfg(unix)]
    for pid in TERMINATING_GROUPS.lock().unwrap_or_else(|err| err.into_inner()).drain(..) {
        unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL); }
    }
}

#[cfg(unix)]
pub fn kill_pid(pid: u32) {
    let mut groups = TERMINATING_GROUPS.lock().unwrap_or_else(|err| err.into_inner());
    if groups.contains(&pid) { return; }
    unsafe {
        if libc::kill(-(pid as libc::pid_t), libc::SIGTERM) == -1 {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
            return;
        }
    }
    groups.push(pid);
    drop(groups);
    if thread::Builder::new().name("child-kill".into()).stack_size(64 * 1024).spawn(move || {
        thread::sleep(Duration::from_millis(300));
        let mut groups = TERMINATING_GROUPS.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(position) = groups.iter().position(|group| *group == pid) {
            unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL); }
            groups.swap_remove(position);
        }
    }).is_err() { finish_cancellations(); }
}

#[cfg(windows)]
pub fn kill_pid(pid: u32) {
    let mut cmd = Command::new("taskkill");
    crate::types::hide_window(&mut cmd);
    let _ = cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

pub fn kill_active_pid(active_pid: &Mutex<Option<u32>>) {
    let active = active_pid.lock().unwrap_or_else(|err| err.into_inner());
    #[cfg(unix)]
    if let Some(pid) = *active { kill_pid(pid); }
    #[cfg(not(unix))]
    {
        let pid = *active;
        drop(active);
        if let Some(pid) = pid { kill_pid(pid); }
    }
}

pub fn cancel_async(active_pid: &Arc<Mutex<Option<u32>>>) {
    #[cfg(unix)]
    kill_active_pid(active_pid);
    #[cfg(windows)]
    {
        let guard = active_pid.lock().unwrap_or_else(|err| err.into_inner());
        let pid = *guard;
        drop(guard);
        if let Some(pid) = pid {
            if thread::Builder::new().name("child-cancel".into()).stack_size(64 * 1024)
                .spawn(move || kill_pid(pid)).is_err() { kill_pid(pid); }
        }
    }
}

pub fn read_capped_and_drain(mut reader: impl Read, cap: usize) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(kept),
            Ok(count) => {
                let take = count.min(cap.saturating_sub(kept.len()));
                kept.extend_from_slice(&buffer[..take]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

pub fn read_capped_tail_and_drain(reader: &mut dyn Read, cap: usize) -> io::Result<Vec<u8>> {
    let mut kept = VecDeque::new();
    let mut buffer = [0; 4096];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(kept.into_iter().collect()),
            Ok(count) => {
                let tail = &buffer[count.saturating_sub(cap)..count];
                let discard = tail.len().saturating_sub(cap.saturating_sub(kept.len()));
                kept.drain(..discard);
                kept.extend(tail);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

pub struct ChildGuard {
    child: Child,
    active_pid: Option<Arc<Mutex<Option<u32>>>>,
    stderr_handle: Option<JoinHandle<io::Result<Vec<u8>>>>,
}

impl ChildGuard {
    pub fn spawn(cmd: &mut Command, active_pid: Option<Arc<Mutex<Option<u32>>>>,
        cancel_check: Option<&dyn Fn() -> bool>, stderr_mode: StderrMode) -> io::Result<Self> {
        configure_command(cmd);
        cmd.stderr(if stderr_mode == StderrMode::Null { Stdio::null() } else { Stdio::piped() });
        let check = || {
            if cancel_check.is_some_and(|check| check()) {
                Err(io::Error::new(io::ErrorKind::Interrupted, "Process cancelled"))
            } else { Ok(()) }
        };
        let child = if let Some(ref slot) = active_pid {
            let mut active = slot.lock().unwrap_or_else(|err| err.into_inner());
            check()?;
            let child = cmd.spawn()?;
            *active = Some(child.id());
            child
        } else { check()?; cmd.spawn()? };
        let mut guard = Self { child, active_pid, stderr_handle: None };
        if let StderrMode::Head(cap) | StderrMode::Tail(cap) = stderr_mode {
            if let Some(mut pipe) = guard.child.stderr.take() {
                guard.stderr_handle = Some(thread::Builder::new().name("fp-stderr-drain".into())
                    .stack_size(128 * 1024).spawn(move || match stderr_mode {
                        StderrMode::Tail(_) => read_capped_tail_and_drain(&mut pipe, cap),
                        _ => read_capped_and_drain(&mut pipe, cap),
                    })?);
            }
        }
        Ok(guard)
    }

    pub fn id(&self) -> u32 { self.child.id() }
    pub fn take_stdout(&mut self) -> Option<ChildStdout> { self.child.stdout.take() }
    pub fn take_stderr(&mut self) -> Option<ChildStderr> { self.child.stderr.take() }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(ref slot) = self.active_pid {
            let mut active = slot.lock().unwrap_or_else(|err| err.into_inner());
            let status = self.child.try_wait()?;
            if status.is_some() && *active == Some(self.child.id()) { *active = None; }
            Ok(status)
        } else { self.child.try_wait() }
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        if self.active_pid.is_none() { return self.child.wait(); }
        loop {
            if let Some(status) = self.try_wait()? { return Ok(status); }
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn wait_with_timeout(&mut self, timeout: Duration, cancel: &AtomicBool) -> Option<ExitStatus> {
        let start = Instant::now();
        while !cancel.load(Ordering::Acquire) {
            match self.try_wait() {
                Ok(Some(status)) => return Some(status),
                Err(_) => return None,
                Ok(None) => {
                    if start.elapsed() >= timeout { return None; }
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
        None
    }

    pub fn finish_stderr(&mut self) -> io::Result<Vec<u8>> {
        match self.stderr_handle.take() {
            Some(handle) => handle.join().map_err(|_| io::Error::other("Process stderr reader panicked"))?,
            None => Ok(Vec::new()),
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(ref slot) = self.active_pid {
            let mut active = slot.lock().unwrap_or_else(|err| err.into_inner());
            let running = self.child.try_wait().ok().flatten().is_none();
            #[cfg(unix)]
            if running { kill_pid(self.child.id()); }
            if *active == Some(self.child.id()) { *active = None; }
            #[cfg(not(unix))]
            {
                drop(active);
                if running { kill_pid(self.child.id()); }
            }
        } else if self.child.try_wait().ok().flatten().is_none() { kill_pid(self.child.id()); }
        let _ = self.child.wait();
        if let Some(handle) = self.stderr_handle.take() { let _ = handle.join(); }
    }
}

pub fn output_cancellable_capped(cmd: &mut Command, active_pid: &Arc<Mutex<Option<u32>>>,
    generation: Option<(&AtomicU64, u64)>, stdout_cap: usize, stderr_cap: usize) -> io::Result<Output> {
    let cancelled = || generation.is_some_and(|(current, expected)| current.load(Ordering::Acquire) != expected);
    let mut guard = ChildGuard::spawn(cmd, Some(Arc::clone(active_pid)), Some(&cancelled), StderrMode::ManualPipe)?;
    thread::scope(|scope| {
        let stdout_reader = match guard.take_stdout() {
            Some(mut pipe) => Some(thread::Builder::new().name("fp-process-output".into())
                .stack_size(128 * 1024).spawn_scoped(scope, move || {
                    let result = read_capped_and_drain(&mut pipe, stdout_cap);
                    if result.is_err() { kill_active_pid(active_pid); }
                    result
                })?),
            None => None,
        };
        let stderr = match guard.take_stderr() {
            Some(mut pipe) => read_capped_and_drain(&mut pipe, stderr_cap),
            None => Ok(Vec::new()),
        };
        if stderr.is_err() { kill_active_pid(active_pid); }
        let status = guard.wait();
        drop(guard);
        let stdout = match stdout_reader {
            Some(reader) => reader.join().map_err(|_| io::Error::other("Process stdout reader panicked"))??,
            None => Vec::new(),
        };
        Ok(Output { status: status?, stdout, stderr: stderr? })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[cfg(unix)]
    use std::io::{BufRead, BufReader};

    #[cfg(unix)]
    #[test]
    fn drop_kills_entire_process_group_including_grandchild() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & echo $!; wait"]).stdout(Stdio::piped());
        let mut guard = ChildGuard::spawn(&mut cmd, None, None, StderrMode::Null).unwrap();
        let mut line = String::new();
        BufReader::new(guard.take_stdout().unwrap()).read_line(&mut line).unwrap();
        let grandchild_pid = line.trim().parse::<libc::pid_t>().unwrap();
        drop(guard);
        finish_cancellations();
        let start = Instant::now();
        loop {
            if unsafe { libc::kill(grandchild_pid, 0) } == -1 {
                assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(2), "grandchild survived drop");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn bounded_stderr_head_and_tail_do_not_deadlock_over_128kib() {
        for mode in [StderrMode::Head(DEFAULT_STDERR_CAP), StderrMode::Tail(DEFAULT_STDERR_CAP)] {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "printf PREFIX >&2; head -c 180224 /dev/zero >&2; printf SUFFIX >&2"]);
            let mut guard = ChildGuard::spawn(&mut cmd, None, None, mode).unwrap();
            assert!(guard.wait_with_timeout(Duration::from_secs(5), &AtomicBool::new(false)).unwrap().success());
            let bytes = guard.finish_stderr().unwrap();
            assert_eq!(bytes.len(), DEFAULT_STDERR_CAP);
            match mode {
                StderrMode::Head(_) => assert!(bytes.starts_with(b"PREFIX")),
                StderrMode::Tail(_) => assert!(bytes.ends_with(b"SUFFIX")),
                _ => unreachable!(),
            }
            assert!(guard.finish_stderr().unwrap().is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn null_stderr_spawns_zero_drainer_threads() {
        let mut guard = ChildGuard::spawn(&mut Command::new("true"), None, None, StderrMode::Null).unwrap();
        assert!(guard.stderr_handle.is_none());
        assert!(guard.take_stderr().is_none());
        assert!(guard.wait().unwrap().success());
        assert!(guard.finish_stderr().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn cancel_async_is_non_blocking_and_terminates_child() {
        let active_pid = Arc::new(Mutex::new(None));
        let mut guard = ChildGuard::spawn(Command::new("sleep").arg("30"), Some(Arc::clone(&active_pid)), None, StderrMode::Null).unwrap();
        assert_eq!(*active_pid.lock().unwrap(), Some(guard.id()));
        let start = Instant::now();
        cancel_async(&active_pid);
        assert!(start.elapsed() < Duration::from_millis(100));
        finish_cancellations();
        assert!(!guard.wait_with_timeout(Duration::from_secs(2), &AtomicBool::new(false)).unwrap().success());
        assert_eq!(*active_pid.lock().unwrap(), None);
    }

    #[test]
    fn pre_canceled_spawn_returns_interrupted_without_spawning() {
        let active_pid = Arc::new(Mutex::new(None));
        for slot in [Some(Arc::clone(&active_pid)), None] {
            let result = ChildGuard::spawn(&mut Command::new("nonexistent-pre-cancelled-command"), slot, Some(&|| true), StderrMode::Null);
            assert_eq!(result.err().unwrap().kind(), io::ErrorKind::Interrupted);
            assert_eq!(*active_pid.lock().unwrap(), None);
        }
    }

    #[test]
    fn drainers_bound_retention_retry_interruptions_and_reach_eof() {
        struct InterruptedOnce { interrupted: bool, bytes: Cursor<Vec<u8>> }
        impl Read for InterruptedOnce {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                self.bytes.read(buffer)
            }
        }
        let bytes: Vec<u8> = (0..20000).map(|index| (index % 251) as u8).collect();
        for cap in [0, 1, 4095, 4096, 4097, 16384, 30000] {
            for tail in [false, true] {
                let mut reader = InterruptedOnce { interrupted: false, bytes: Cursor::new(bytes.clone()) };
                let result = if tail { read_capped_tail_and_drain(&mut reader, cap) } else { read_capped_and_drain(&mut reader, cap) }.unwrap();
                let expected = if tail { &bytes[bytes.len().saturating_sub(cap)..] } else { &bytes[..cap.min(bytes.len())] };
                assert_eq!(result, expected);
                assert_eq!(reader.bytes.position(), bytes.len() as u64);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn output_caps_both_pipes_and_supports_null_stdout() {
        let active_pid = Arc::new(Mutex::new(None));
        for piped in [true, false] {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "head -c 180224 /dev/zero; head -c 180224 /dev/zero >&2"])
                .stdout(if piped { Stdio::piped() } else { Stdio::null() });
            let output = output_cancellable_capped(&mut cmd, &active_pid, None, if piped { 1024 } else { 0 }, DEFAULT_STDERR_CAP).unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout.len(), if piped { 1024 } else { 0 });
            assert_eq!(output.stderr.len(), DEFAULT_STDERR_CAP);
            assert_eq!(*active_pid.lock().unwrap(), None);
        }
    }

    #[test]
    fn output_preserves_interrupted_for_stale_generation() {
        let active_pid = Arc::new(Mutex::new(None));
        let generation = AtomicU64::new(2);
        let result = output_cancellable_capped(&mut Command::new("nonexistent-pre-cancelled-command"), &active_pid, Some((&generation, 1)), 0, 0);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(*active_pid.lock().unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn manual_stderr_and_timeout_leave_cleanup_to_guard() {
        let active_pid = Arc::new(Mutex::new(None));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf error >&2; exec sleep 30"]);
        let mut guard = ChildGuard::spawn(&mut cmd, Some(Arc::clone(&active_pid)), None, StderrMode::ManualPipe).unwrap();
        assert!(guard.stderr_handle.is_none());
        let mut pipe = guard.take_stderr().unwrap();
        let mut bytes = [0; 5];
        pipe.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"error");
        assert!(guard.wait_with_timeout(Duration::from_millis(10), &AtomicBool::new(false)).is_none());
        assert!(guard.wait_with_timeout(Duration::from_secs(2), &AtomicBool::new(true)).is_none());
        drop(guard);
        finish_cancellations();
        assert_eq!(*active_pid.lock().unwrap(), None);
    }
}
