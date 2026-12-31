//! MPRIS2 over the D-Bus wire protocol, without a D-Bus library.
//!
//! One 128 KiB worker sleeps in `poll(-1)` on the bus and a wake pipe. Position
//! ticks only store an atomic; they never wake the worker or emit a signal.

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct MprisSnapshot {
    pub status: &'static str,
    pub title: String,
    pub artist: String,
    pub art_url: String,
    pub track_id_seed: String,
    pub duration_us: i64,
    pub position_us: i64,
    pub volume: f64,
    pub can_go_next: bool,
    pub can_go_previous: bool,
    pub can_play: bool,
    pub can_pause: bool,
}

#[cfg(target_os = "linux")]
pub use imp::MprisHandle;

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
pub struct MprisHandle;

#[cfg(not(target_os = "linux"))]
impl MprisHandle {
    pub fn start<F>(_on_command: F) -> Self
    where
        F: Fn(crate::remote::MediaCommand) + Send + Sync + 'static,
    {
        Self
    }

    pub fn update(&self, _snapshot: MprisSnapshot) {}

    pub fn set_position_us(&self, _position_us: i64) {}

    pub fn shutdown(&mut self) {}
}

impl Drop for MprisHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub(crate) mod imp {
    use super::MprisSnapshot;
    use crate::remote::MediaCommand;
    use std::collections::VecDeque;
    use std::ffi::{OsStr, OsString};
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::net::{SocketAddr, UnixStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    const PATH: &str = "/org/mpris/MediaPlayer2";
    const ROOT: &str = "org.mpris.MediaPlayer2";
    const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    const DBUS: &str = "org.freedesktop.DBus";
    const BUS_NAME: &str = "org.mpris.MediaPlayer2.flyplayer";
    const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
    const CALL: u8 = 1;
    const RETURN: u8 = 2;
    const ERROR: u8 = 3;
    const SIGNAL: u8 = 4;

    pub(crate) struct Shared {
        pending: Mutex<Option<MprisSnapshot>>,
        position: Arc<AtomicI64>,
        pub(crate) stopped: AtomicBool,
    }

    pub struct MprisHandle {
        shared: Arc<Shared>,
        wake: Option<Arc<WakePipe>>,
        worker: Option<JoinHandle<()>>,
    }

    impl Shared {
        pub(crate) fn for_tray() -> Self {
            Self {
                pending: Mutex::new(None),
                position: Arc::new(AtomicI64::new(0)),
                stopped: AtomicBool::new(false),
            }
        }
    }

    impl MprisHandle {
        pub fn start<F>(on_command: F) -> Self
        where
            F: Fn(MediaCommand) + Send + Sync + 'static,
        {
            Self::spawn(on_command, connect_session_bus)
        }

        fn spawn<F, C>(on_command: F, connect: C) -> Self
        where
            F: Fn(MediaCommand) + Send + Sync + 'static,
            C: FnOnce() -> io::Result<UnixStream> + Send + 'static,
        {
            let shared = Arc::new(Shared {
                pending: Mutex::new(None),
                position: Arc::new(AtomicI64::new(0)),
                stopped: AtomicBool::new(false),
            });
            let mut handle = Self {
                shared,
                wake: None,
                worker: None,
            };
            let Ok(wake) = WakePipe::new().map(Arc::new) else {
                handle.shared.stopped.store(true, Ordering::Release);
                return handle;
            };
            let worker_shared = Arc::clone(&handle.shared);
            let worker_wake = Arc::clone(&wake);
            match thread::Builder::new()
                .name("mpris2".into())
                .stack_size(128 * 1024)
                .spawn(move || {
                    let _ = connect().and_then(|stream| {
                        run_worker(stream, &worker_wake, &worker_shared, &on_command)
                    });
                    worker_shared.stopped.store(true, Ordering::Release);
                }) {
                Ok(worker) => {
                    handle.wake = Some(wake);
                    handle.worker = Some(worker);
                }
                Err(_) => handle.shared.stopped.store(true, Ordering::Release),
            }
            handle
        }

        pub fn update(&self, snapshot: MprisSnapshot) {
            if self.shared.stopped.load(Ordering::Acquire) {
                return;
            }
            {
                let mut pending = self
                    .shared
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                self.shared
                    .position
                    .store(snapshot.position_us, Ordering::Relaxed);
                *pending = Some(snapshot);
            }
            if let Some(wake) = &self.wake {
                wake.signal();
            }
        }

        pub fn set_position_us(&self, position_us: i64) {
            self.shared.position.store(position_us, Ordering::Relaxed);
        }

        pub fn shutdown(&mut self) {
            self.shared.stopped.store(true, Ordering::Release);
            if let Some(wake) = &self.wake {
                wake.signal();
            }
            if let Some(worker) = self.worker.take() {
                // A callback may own the last handle; never try to join ourselves.
                if worker.thread().id() != thread::current().id() {
                    let _ = worker.join();
                }
            }
            self.wake = None;
            self.shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
    }

    pub(crate) struct WakePipe {
        read: OwnedFd,
        write: OwnedFd,
    }

    impl WakePipe {
        pub(crate) fn new() -> io::Result<Self> {
            let mut fds = [-1; 2];
            // SAFETY: pipe2 initializes exactly these two descriptors on success.
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: each newly created descriptor is owned exactly once.
            Ok(unsafe {
                Self {
                    read: OwnedFd::from_raw_fd(fds[0]),
                    write: OwnedFd::from_raw_fd(fds[1]),
                }
            })
        }

        pub(crate) fn signal(&self) {
            loop {
                // Both ends live in this object, so the reader cannot disappear
                // underneath a write even after the worker exits (no SIGPIPE).
                // SAFETY: the descriptor and one-byte buffer remain valid.
                let result =
                    unsafe { libc::write(self.write.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
                if result >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    // EAGAIN means a wakeup is already pending.
                    return;
                }
            }
        }

        fn drain(&self) {
            let mut bytes = [0u8; 256];
            loop {
                // SAFETY: the descriptor and writable buffer remain valid.
                let result = unsafe {
                    libc::read(
                        self.read.as_raw_fd(),
                        bytes.as_mut_ptr().cast(),
                        bytes.len(),
                    )
                };
                if result > 0 {
                    continue;
                }
                if result == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    return;
                }
            }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum BusAddress {
        Path(PathBuf),
        Abstract(Vec<u8>),
    }

    fn unescape(bytes: &[u8]) -> Option<Vec<u8>> {
        fn hex(byte: u8) -> Option<u8> {
            match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                b'A'..=b'F' => Some(byte - b'A' + 10),
                _ => None,
            }
        }
        let mut result = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' {
                result.push(hex(*bytes.get(index + 1)?)? * 16 + hex(*bytes.get(index + 2)?)?);
                index += 3;
            } else {
                result.push(bytes[index]);
                index += 1;
            }
        }
        Some(result)
    }

    fn bus_addresses(address: Option<&OsStr>, runtime: Option<&OsStr>) -> Vec<BusAddress> {
        let mut addresses = Vec::new();
        for entry in address.unwrap_or_default().as_bytes().split(|&b| b == b';') {
            let Some(attributes) = entry.strip_prefix(b"unix:") else {
                continue;
            };
            let mut socket = None;
            let mut invalid = false;
            for attribute in attributes.split(|&b| b == b',') {
                let mut pair = attribute.splitn(2, |&b| b == b'=');
                let key = pair.next().unwrap_or_default();
                if !matches!(key, b"path" | b"abstract") {
                    continue;
                }
                if socket.is_some() {
                    invalid = true;
                }
                socket = pair
                    .next()
                    .and_then(unescape)
                    .filter(|v| !v.is_empty())
                    .and_then(|v| {
                        if key == b"abstract" {
                            Some(BusAddress::Abstract(v))
                        } else if v.contains(&0) {
                            None
                        } else {
                            Some(BusAddress::Path(PathBuf::from(OsString::from_vec(v))))
                        }
                    });
                invalid |= socket.is_none();
            }
            if let Some(socket) = socket.filter(|_| !invalid) {
                addresses.push(socket);
            }
        }
        if let Some(runtime) = runtime.filter(|v| !v.is_empty()) {
            let fallback = BusAddress::Path(PathBuf::from(runtime).join("bus"));
            if !addresses.contains(&fallback) {
                addresses.push(fallback);
            }
        }
        addresses
    }

    fn connect_address(address: &BusAddress) -> io::Result<UnixStream> {
        match address {
            BusAddress::Path(path) => UnixStream::connect(path),
            BusAddress::Abstract(name) => {
                // SocketAddrExt supplies the leading NUL and the exact name length.
                UnixStream::connect_addr(&SocketAddr::from_abstract_name(name)?)
            }
        }
    }

    pub(crate) fn connect_session_bus() -> io::Result<UnixStream> {
        for address in bus_addresses(
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS").as_deref(),
            std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        ) {
            if let Ok(stream) = connect_address(&address) {
                return Ok(stream);
            }
        }
        Err(io::Error::new(io::ErrorKind::NotFound, "no session bus"))
    }

    fn invalid() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, "invalid D-Bus message")
    }

    fn aligned(offset: usize, alignment: usize) -> usize {
        (offset + alignment - 1) & !(alignment - 1)
    }

    fn alignment(signature: &str) -> usize {
        match signature.as_bytes()[0] {
            b'y' | b'g' | b'v' => 1,
            b'n' | b'q' => 2,
            b'x' | b't' | b'd' | b'(' | b'{' => 8,
            _ => 4,
        }
    }

    // Validate signatures before using them to drive decoding. Dictionary entries
    // are legal only as array elements; variants must contain exactly one type.
    fn type_end(sig: &[u8], start: usize, depth: usize, dict: bool) -> io::Result<usize> {
        if depth > 32 {
            return Err(invalid());
        }
        let mut next = start + 1;
        match *sig.get(start).ok_or_else(invalid)? {
            b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g'
            | b'h' | b'v' => {}
            b'a' => next = type_end(sig, next, depth + 1, true)?,
            b'(' => {
                let first = next;
                while sig.get(next) != Some(&b')') {
                    next = type_end(sig, next, depth + 1, false)?;
                }
                if next == first {
                    return Err(invalid());
                }
                next += 1;
            }
            b'{' if dict => {
                if !sig.get(next).is_some_and(|b| b"ybnqiuxtdsogh".contains(b)) {
                    return Err(invalid());
                }
                next = type_end(sig, next, depth + 1, false)?;
                next = type_end(sig, next, depth + 1, false)?;
                if sig.get(next) != Some(&b'}') {
                    return Err(invalid());
                }
                next += 1;
            }
            _ => return Err(invalid()),
        }
        Ok(next)
    }

    fn validate_signature(signature: &str) -> io::Result<()> {
        if signature.len() > 255 {
            return Err(invalid());
        }
        let mut at = 0;
        while at < signature.len() {
            at = type_end(signature.as_bytes(), at, 0, false)?;
        }
        Ok(())
    }

    fn valid_path(path: &str) -> bool {
        path == "/"
            || (path.starts_with('/')
                && path[1..].split('/').all(|part| {
                    !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                }))
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(crate) enum Value {
        Byte(u8),
        Bool(bool),
        I16(i16),
        U16(u16),
        I32(i32),
        U32(u32),
        I64(i64),
        U64(u64),
        Double(f64),
        String(String),
        Path(String),
        Signature(String),
        Fd(u32),
        Array(String, Vec<Value>),
        Struct(Vec<Value>),
        Variant(Box<Value>),
    }

    impl Value {
        fn signature(&self) -> String {
            match self {
                Self::Byte(_) => "y".into(),
                Self::Bool(_) => "b".into(),
                Self::I16(_) => "n".into(),
                Self::U16(_) => "q".into(),
                Self::I32(_) => "i".into(),
                Self::U32(_) => "u".into(),
                Self::I64(_) => "x".into(),
                Self::U64(_) => "t".into(),
                Self::Double(_) => "d".into(),
                Self::String(_) => "s".into(),
                Self::Path(_) => "o".into(),
                Self::Signature(_) => "g".into(),
                Self::Fd(_) => "h".into(),
                Self::Array(element, _) => format!("a{element}"),
                Self::Struct(fields) => format!("({})", body_signature(fields)),
                Self::Variant(_) => "v".into(),
            }
        }
    }

    fn body_signature(values: &[Value]) -> String {
        values.iter().map(Value::signature).collect()
    }

    #[derive(Default)]
    struct Writer(Vec<u8>);

    impl Writer {
        fn align(&mut self, alignment: usize) {
            self.0.resize(aligned(self.0.len(), alignment), 0);
        }

        fn u32(&mut self, value: u32) {
            self.align(4);
            self.0.extend_from_slice(&value.to_le_bytes());
        }

        fn string(&mut self, value: &str) -> io::Result<()> {
            if value.as_bytes().contains(&0) {
                return Err(invalid());
            }
            self.u32(value.len().try_into().map_err(|_| invalid())?);
            self.0.extend_from_slice(value.as_bytes());
            self.0.push(0);
            Ok(())
        }

        fn signature(&mut self, signature: &str) -> io::Result<()> {
            validate_signature(signature)?;
            self.0.push(signature.len() as u8);
            self.0.extend_from_slice(signature.as_bytes());
            self.0.push(0);
            Ok(())
        }

        fn value(&mut self, value: &Value) -> io::Result<()> {
            match value {
                Value::Byte(value) => self.0.push(*value),
                Value::Bool(value) => self.u32(u32::from(*value)),
                Value::I16(value) => {
                    self.align(2);
                    self.0.extend_from_slice(&value.to_le_bytes());
                }
                Value::U16(value) => {
                    self.align(2);
                    self.0.extend_from_slice(&value.to_le_bytes());
                }
                Value::I32(value) => self.u32(*value as u32),
                Value::U32(value) | Value::Fd(value) => self.u32(*value),
                Value::I64(value) => {
                    self.align(8);
                    self.0.extend_from_slice(&value.to_le_bytes());
                }
                Value::U64(value) => {
                    self.align(8);
                    self.0.extend_from_slice(&value.to_le_bytes());
                }
                Value::Double(value) => {
                    self.align(8);
                    self.0.extend_from_slice(&value.to_le_bytes());
                }
                Value::String(value) => self.string(value)?,
                Value::Path(value) => {
                    if !valid_path(value) {
                        return Err(invalid());
                    }
                    self.string(value)?;
                }
                Value::Signature(value) => self.signature(value)?,
                Value::Array(element, values) => {
                    if type_end(element.as_bytes(), 0, 0, true)? != element.len() {
                        return Err(invalid());
                    }
                    self.align(4);
                    let length_offset = self.0.len();
                    self.u32(0);
                    // The element padding is present even when there are NO elements.
                    // It is not included in the array's byte length.
                    self.align(alignment(element));
                    let start = self.0.len();
                    for value in values {
                        self.value(value)?;
                    }
                    let length: u32 = (self.0.len() - start).try_into().map_err(|_| invalid())?;
                    self.0[length_offset..length_offset + 4].copy_from_slice(&length.to_le_bytes());
                }
                Value::Struct(fields) => {
                    self.align(8);
                    for field in fields {
                        self.value(field)?;
                    }
                }
                Value::Variant(value) => {
                    self.signature(&value.signature())?;
                    self.value(value)?;
                }
            }
            Ok(())
        }
    }

    struct Reader<'a> {
        bytes: &'a [u8],
        at: usize,
    }

    impl<'a> Reader<'a> {
        fn new(bytes: &'a [u8]) -> Self {
            Self { bytes, at: 0 }
        }

        fn take(&mut self, length: usize) -> io::Result<&'a [u8]> {
            let end = self.at.checked_add(length).ok_or_else(invalid)?;
            let bytes = self.bytes.get(self.at..end).ok_or_else(invalid)?;
            self.at = end;
            Ok(bytes)
        }

        fn align(&mut self, alignment: usize) -> io::Result<()> {
            let padding = aligned(self.at, alignment) - self.at;
            if self.take(padding)?.iter().any(|&b| b != 0) {
                return Err(invalid());
            }
            Ok(())
        }

        fn fixed<const N: usize>(&mut self, alignment: usize) -> io::Result<[u8; N]> {
            self.align(alignment)?;
            self.take(N)?.try_into().map_err(|_| invalid())
        }

        fn u32(&mut self) -> io::Result<u32> {
            Ok(u32::from_le_bytes(self.fixed(4)?))
        }

        fn text(&mut self, signature: bool) -> io::Result<String> {
            let length = if signature {
                self.take(1)?[0] as usize
            } else {
                self.u32()? as usize
            };
            let bytes = self.take(length)?;
            if self.take(1)? != [0] || bytes.contains(&0) {
                return Err(invalid());
            }
            let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
            if signature {
                validate_signature(text)?;
            }
            Ok(text.into())
        }

        fn value(&mut self, signature: &str, depth: usize) -> io::Result<Value> {
            if depth > 64 {
                return Err(invalid());
            }
            Ok(
                match signature.as_bytes().first().copied().ok_or_else(invalid)? {
                    b'y' => Value::Byte(self.take(1)?[0]),
                    b'b' => Value::Bool(match self.u32()? {
                        0 => false,
                        1 => true,
                        _ => return Err(invalid()),
                    }),
                    b'n' => Value::I16(i16::from_le_bytes(self.fixed(2)?)),
                    b'q' => Value::U16(u16::from_le_bytes(self.fixed(2)?)),
                    b'i' => Value::I32(i32::from_le_bytes(self.fixed(4)?)),
                    b'u' => Value::U32(self.u32()?),
                    b'x' => Value::I64(i64::from_le_bytes(self.fixed(8)?)),
                    b't' => Value::U64(u64::from_le_bytes(self.fixed(8)?)),
                    b'd' => Value::Double(f64::from_le_bytes(self.fixed(8)?)),
                    b's' => Value::String(self.text(false)?),
                    b'o' => {
                        let path = self.text(false)?;
                        if !valid_path(&path) {
                            return Err(invalid());
                        }
                        Value::Path(path)
                    }
                    b'g' => Value::Signature(self.text(true)?),
                    b'h' => Value::Fd(self.u32()?),
                    b'a' => {
                        let element = &signature[1..];
                        let length = self.u32()? as usize;
                        // Consume element alignment BEFORE testing the byte length.
                        self.align(alignment(element))?;
                        let end = self.at.checked_add(length).ok_or_else(invalid)?;
                        let bytes = self.bytes.get(..end).ok_or_else(invalid)?;
                        let mut array = Self { bytes, at: self.at };
                        let mut values = Vec::new();
                        while array.at < end {
                            values.push(array.value(element, depth + 1)?);
                        }
                        self.at = end;
                        Value::Array(element.into(), values)
                    }
                    b'(' | b'{' => {
                        self.align(8)?;
                        let inner = &signature[1..signature.len() - 1];
                        let mut fields = Vec::new();
                        let mut at = 0;
                        while at < inner.len() {
                            let end = type_end(inner.as_bytes(), at, 0, false)?;
                            fields.push(self.value(&inner[at..end], depth + 1)?);
                            at = end;
                        }
                        Value::Struct(fields)
                    }
                    b'v' => {
                        let inner = self.text(true)?;
                        if type_end(inner.as_bytes(), 0, 0, false)? != inner.len() {
                            return Err(invalid());
                        }
                        Value::Variant(Box::new(self.value(&inner, depth + 1)?))
                    }
                    _ => return Err(invalid()),
                },
            )
        }

        fn body(&mut self, signature: &str) -> io::Result<Vec<Value>> {
            validate_signature(signature)?;
            let mut at = 0;
            let mut values = Vec::new();
            while at < signature.len() {
                let end = type_end(signature.as_bytes(), at, 0, false)?;
                values.push(self.value(&signature[at..end], 0)?);
                at = end;
            }
            if self.at != self.bytes.len() {
                return Err(invalid());
            }
            Ok(values)
        }
    }

    #[derive(Debug)]
    pub(crate) struct Message {
        pub(crate) kind: u8,
        flags: u8,
        pub(crate) serial: u32,
        headers: Vec<(u8, Value)>,
        pub(crate) body: Vec<Value>,
    }

    impl Message {
        pub(crate) fn text(&self, code: u8) -> Option<&str> {
            self.headers.iter().find_map(|(key, value)| {
                if *key != code {
                    return None;
                }
                match value {
                    Value::String(text) | Value::Path(text) | Value::Signature(text) => {
                        Some(text.as_str())
                    }
                    _ => None,
                }
            })
        }

        pub(crate) fn reply_serial(&self) -> Option<u32> {
            self.headers
                .iter()
                .find_map(|(key, value)| match (key, value) {
                    (5, Value::U32(serial)) => Some(*serial),
                    _ => None,
                })
        }
    }

    pub(crate) fn encode_message(
        kind: u8,
        flags: u8,
        serial: u32,
        headers: &[(u8, Value)],
        body: &[Value],
    ) -> io::Result<Vec<u8>> {
        let signature = body_signature(body);
        validate_signature(&signature)?;
        let mut payload = Writer::default();
        for value in body {
            payload.value(value)?;
        }
        let mut writer = Writer(vec![b'l', kind, flags, 1]);
        writer.u32(payload.0.len().try_into().map_err(|_| invalid())?);
        writer.u32(serial);
        writer.u32(0);
        for (code, value) in headers {
            writer.align(8);
            writer.0.push(*code);
            writer.value(&Value::Variant(Box::new(value.clone())))?;
        }
        if !signature.is_empty() {
            writer.align(8);
            writer.0.push(8);
            writer.value(&Value::Variant(Box::new(Value::Signature(signature))))?;
        }
        let length: u32 = (writer.0.len() - 16).try_into().map_err(|_| invalid())?;
        writer.0[12..16].copy_from_slice(&length.to_le_bytes());
        writer.align(8);
        writer.0.extend_from_slice(&payload.0);
        if writer.0.len() > MAX_MESSAGE_BYTES {
            return Err(invalid());
        }
        Ok(writer.0)
    }

    pub(crate) fn frame_length(bytes: &[u8]) -> io::Result<Option<usize>> {
        if bytes.len() < 16 {
            return Ok(None);
        }
        if bytes[0] != b'l' || bytes[3] != 1 || !(CALL..=SIGNAL).contains(&bytes[1]) {
            return Err(invalid());
        }
        let body = u32::from_le_bytes(bytes[4..8].try_into().map_err(|_| invalid())?) as usize;
        let headers = u32::from_le_bytes(bytes[12..16].try_into().map_err(|_| invalid())?) as usize;
        if headers > MAX_MESSAGE_BYTES || body > MAX_MESSAGE_BYTES {
            return Err(invalid());
        }
        let length = aligned(16 + headers, 8)
            .checked_add(body)
            .ok_or_else(invalid)?;
        if length > MAX_MESSAGE_BYTES {
            return Err(invalid());
        }
        Ok(Some(length))
    }

    pub(crate) fn decode_message(bytes: &[u8]) -> io::Result<Message> {
        if frame_length(bytes)? != Some(bytes.len()) {
            return Err(invalid());
        }
        let serial = u32::from_le_bytes(bytes[8..12].try_into().map_err(|_| invalid())?);
        if serial == 0 {
            return Err(invalid());
        }
        let header_length =
            u32::from_le_bytes(bytes[12..16].try_into().map_err(|_| invalid())?) as usize;
        let header_end = 16 + header_length;
        let body_start = aligned(header_end, 8);
        let mut reader = Reader {
            bytes: &bytes[..header_end],
            at: 16,
        };
        let mut headers = Vec::new();
        let mut seen = [false; 256];
        while reader.at < header_end {
            reader.align(8)?;
            let code = reader.take(1)?[0];
            if code == 0 || std::mem::replace(&mut seen[code as usize], true) {
                return Err(invalid());
            }
            let signature = reader.text(true)?;
            if type_end(signature.as_bytes(), 0, 0, false)? != signature.len() {
                return Err(invalid());
            }
            let expected = match code {
                1 => "o",
                2 | 3 | 4 | 6 | 7 => "s",
                5 | 9 => "u",
                8 => "g",
                _ => &signature,
            };
            if signature != expected {
                return Err(invalid());
            }
            headers.push((code, reader.value(&signature, 0)?));
        }
        if bytes[header_end..body_start].iter().any(|&b| b != 0) {
            return Err(invalid());
        }
        let mut message = Message {
            kind: bytes[1],
            flags: bytes[2],
            serial,
            headers,
            body: Vec::new(),
        };
        message.body = Reader::new(&bytes[body_start..]).body(message.text(8).unwrap_or(""))?;
        Ok(message)
    }

    pub(crate) enum Ready {
        Socket,
        Wake,
    }

    pub(crate) struct Bus<'a> {
        stream: UnixStream,
        input: Vec<u8>,
        serial: u32,
        pub(crate) pending_calls: VecDeque<Message>,
        wake: &'a WakePipe,
        shared: &'a Shared,
    }

    impl<'a> Bus<'a> {
        pub(crate) fn new(stream: UnixStream, wake: &'a WakePipe, shared: &'a Shared) -> io::Result<Self> {
            stream.set_nonblocking(true)?;
            Ok(Self {
                stream,
                input: Vec::new(),
                serial: 1,
                pending_calls: VecDeque::new(),
                wake,
                shared,
            })
        }

        pub(crate) fn poll(&self, events: libc::c_short) -> io::Result<Ready> {
            loop {
                if self.shared.stopped.load(Ordering::Acquire) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "MPRIS stopped"));
                }
                let mut fds = [
                    libc::pollfd {
                        fd: self.stream.as_raw_fd(),
                        events,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: self.wake.read.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                // SAFETY: poll receives two live descriptors and their writable
                // pollfd records. No timeout or periodic work is scheduled.
                let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
                if result < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                if fds[1].revents != 0 {
                    self.wake.drain();
                    return Ok(Ready::Wake);
                }
                if fds[0].revents & libc::POLLNVAL != 0 {
                    return Err(invalid());
                }
                if fds[0].revents != 0 {
                    return Ok(Ready::Socket);
                }
            }
        }

        fn wait_io(&self, events: libc::c_short) -> io::Result<()> {
            while matches!(self.poll(events)?, Ready::Wake) {}
            Ok(())
        }

        fn write(&mut self, mut bytes: &[u8]) -> io::Result<()> {
            while !bytes.is_empty() {
                if self.shared.stopped.load(Ordering::Acquire) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "MPRIS stopped"));
                }
                match self.stream.write(bytes) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(length) => bytes = &bytes[length..],
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        self.wait_io(libc::POLLOUT)?
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }

        pub(crate) fn authenticate(&mut self) -> io::Result<()> {
            // SAFETY: getuid has no arguments or memory preconditions.
            let uid = unsafe { libc::getuid() }.to_string();
            let hex: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
            self.write(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())?;
            let mut line = Vec::new();
            loop {
                let mut byte = [0u8];
                match self.stream.read(&mut byte) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(_) => {
                        line.push(byte[0]);
                        if line.ends_with(b"\r\n") {
                            break;
                        }
                        if line.len() > 1024 {
                            return Err(invalid());
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        self.wait_io(libc::POLLIN)?
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            let guid = line
                .strip_prefix(b"OK ")
                .and_then(|s| s.strip_suffix(b"\r\n"))
                .ok_or_else(invalid)?;
            if guid.len() != 32 || !guid.iter().all(u8::is_ascii_hexdigit) {
                return Err(invalid());
            }
            self.write(b"BEGIN\r\n")
        }

        pub(crate) fn send(&mut self, kind: u8, headers: &[(u8, Value)], body: &[Value]) -> io::Result<u32> {
            let serial = self.serial;
            self.serial = serial.wrapping_add(1).max(1);
            self.write(&encode_message(kind, 0, serial, headers, body)?)?;
            Ok(serial)
        }

        pub(crate) fn read_input(&mut self) -> io::Result<()> {
            let mut bytes = [0u8; 4096];
            match self.stream.read(&mut bytes) {
                Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(length) => {
                    if self.input.len() + length > MAX_MESSAGE_BYTES {
                        return Err(invalid());
                    }
                    self.input.extend_from_slice(&bytes[..length]);
                    Ok(())
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }

        pub(crate) fn buffered_message(&mut self) -> io::Result<Option<Message>> {
            if let Some(length) = frame_length(&self.input)? {
                if self.input.len() >= length {
                    let message = decode_message(&self.input[..length])?;
                    self.input.drain(..length);
                    return Ok(Some(message));
                }
            }
            Ok(None)
        }

        pub(crate) fn receive(&mut self) -> io::Result<Message> {
            loop {
                if let Some(message) = self.buffered_message()? {
                    return Ok(message);
                }
                self.wait_io(libc::POLLIN)?;
                self.read_input()?;
            }
        }

        pub(crate) fn call(&mut self, destination: &str, path: &str, interface: &str, member: &str, body: &[Value]) -> io::Result<Message> {
            let serial = self.send(CALL, &[(1, Value::Path(path.into())), (2, text(interface)), (3, text(member)), (6, text(destination))], body)?;
            loop {
                let message = self.receive()?;
                if message.reply_serial() == Some(serial) {
                    return if message.kind == RETURN { Ok(message) } else { Err(invalid()) };
                }
                if message.kind == CALL || message.kind == SIGNAL {
                    if self.pending_calls.len() >= 256 { return Err(invalid()); }
                    self.pending_calls.push_back(message);
                }
            }
        }

        pub(crate) fn call_bus(&mut self, member: &str, body: &[Value]) -> io::Result<Message> {
            self.call(DBUS, "/org/freedesktop/DBus", DBUS, member, body)
        }

        fn register(&mut self) -> io::Result<()> {
            self.authenticate()?;
            let hello = self.call_bus("Hello", &[])?;
            if !matches!(hello.body.as_slice(), [Value::String(name)] if name.starts_with(':')) {
                return Err(invalid());
            }
            for name in [
                BUS_NAME.to_string(),
                format!("{BUS_NAME}.instance{}", std::process::id()),
            ] {
                let reply = self.call_bus("RequestName", &[Value::String(name), Value::U32(4)])?;
                match reply.body.as_slice() {
                    [Value::U32(1 | 4)] => return Ok(()),
                    [Value::U32(2 | 3)] => {}
                    _ => return Err(invalid()),
                }
            }
            Err(io::Error::new(io::ErrorKind::AddrInUse, "MPRIS name taken"))
        }

        pub(crate) fn reply(
            &mut self,
            call: &Message,
            result: Result<Vec<Value>, (&str, &str)>,
        ) -> io::Result<()> {
            if call.flags & 1 != 0 {
                return Ok(());
            }
            let mut headers = vec![(5, Value::U32(call.serial))];
            if let Some(sender) = call.text(7) {
                headers.push((6, Value::String(sender.into())));
            }
            match result {
                Ok(body) => self.send(RETURN, &headers, &body)?,
                Err((name, message)) => {
                    headers.push((
                        4,
                        Value::String(format!("org.freedesktop.DBus.Error.{name}")),
                    ));
                    self.send(ERROR, &headers, &[Value::String(message.into())])?
                }
            };
            Ok(())
        }

        fn changed(&mut self, properties: Vec<(&str, Value)>) -> io::Result<()> {
            if !properties.is_empty() {
                self.send(
                    SIGNAL,
                    &[
                        (1, Value::Path(PATH.into())),
                        (2, Value::String(PROPERTIES.into())),
                        (3, Value::String("PropertiesChanged".into())),
                    ],
                    &[
                        Value::String(PLAYER.into()),
                        dictionary(properties),
                        Value::Array("s".into(), Vec::new()),
                    ],
                )?;
            }
            Ok(())
        }
    }

    fn stopped_snapshot() -> MprisSnapshot {
        MprisSnapshot {
            status: "Stopped",
            title: String::new(),
            artist: String::new(),
            art_url: String::new(),
            track_id_seed: String::new(),
            duration_us: 0,
            position_us: 0,
            volume: 1.0,
            can_go_next: false,
            can_go_previous: false,
            can_play: false,
            can_pause: false,
        }
    }

    fn volume(value: f64) -> f64 {
        if value.is_nan() {
            0.0
        } else {
            value.clamp(0.0, 1.0)
        }
    }

    pub(crate) fn text(value: &str) -> Value {
        Value::String(value.replace('\0', ""))
    }

    pub(crate) fn dictionary(properties: Vec<(&str, Value)>) -> Value {
        Value::Array(
            "{sv}".into(),
            properties
                .into_iter()
                .map(|(name, value)| {
                    Value::Struct(vec![
                        Value::String(name.into()),
                        Value::Variant(Box::new(value)),
                    ])
                })
                .collect(),
        )
    }

    fn metadata(snapshot: &MprisSnapshot) -> Value {
        let track_id = if snapshot.track_id_seed.is_empty() {
            "/org/mpris/MediaPlayer2/TrackList/NoTrack".into()
        } else {
            let hex: String = snapshot
                .track_id_seed
                .bytes()
                .map(|b| format!("{b:02x}"))
                .collect();
            format!("/org/mpris/MediaPlayer2/track/{hex}")
        };
        let mut properties = vec![
            ("mpris:trackid", Value::Path(track_id)),
            ("xesam:title", text(&snapshot.title)),
            (
                "xesam:artist",
                Value::Array(
                    "s".into(),
                    if snapshot.artist.is_empty() {
                        Vec::new()
                    } else {
                        vec![text(&snapshot.artist)]
                    },
                ),
            ),
        ];
        if snapshot.duration_us > 0 {
            properties.push(("mpris:length", Value::I64(snapshot.duration_us)));
        }
        if ["http://", "https://", "file://"]
            .iter()
            .any(|prefix| snapshot.art_url.starts_with(prefix))
            && !snapshot.art_url.as_bytes().contains(&0)
        {
            properties.push(("mpris:artUrl", Value::String(snapshot.art_url.clone())));
        }
        dictionary(properties)
    }

    fn root_properties() -> Vec<(&'static str, Value)> {
        vec![
            ("Identity", Value::String("FlyPlayer".into())),
            ("DesktopEntry", Value::String("flyplayer".into())),
            ("CanQuit", Value::Bool(false)),
            ("CanRaise", Value::Bool(false)),
            ("HasTrackList", Value::Bool(false)),
            ("SupportedUriSchemes", Value::Array("s".into(), Vec::new())),
            ("SupportedMimeTypes", Value::Array("s".into(), Vec::new())),
        ]
    }

    fn player_properties(snapshot: &MprisSnapshot, position: i64) -> Vec<(&'static str, Value)> {
        vec![
            (
                "PlaybackStatus",
                Value::String(
                    match snapshot.status {
                        "Playing" => "Playing",
                        "Paused" => "Paused",
                        _ => "Stopped",
                    }
                    .into(),
                ),
            ),
            ("Metadata", metadata(snapshot)),
            ("Position", Value::I64(position)),
            ("Rate", Value::Double(1.0)),
            ("MinimumRate", Value::Double(1.0)),
            ("MaximumRate", Value::Double(1.0)),
            ("Volume", Value::Double(volume(snapshot.volume))),
            ("CanGoNext", Value::Bool(snapshot.can_go_next)),
            ("CanGoPrevious", Value::Bool(snapshot.can_go_previous)),
            ("CanPlay", Value::Bool(snapshot.can_play)),
            ("CanPause", Value::Bool(snapshot.can_pause)),
            ("CanControl", Value::Bool(true)),
            ("CanSeek", Value::Bool(false)),
        ]
    }

    fn changed_properties(old: &MprisSnapshot, new: &MprisSnapshot) -> Vec<(&'static str, Value)> {
        let previous = player_properties(old, 0);
        player_properties(new, 0)
            .into_iter()
            .filter(|property| !previous.contains(property))
            .collect()
    }

    type MethodResult = Result<Vec<Value>, (&'static str, &'static str)>;

    fn property_call(
        call: &Message,
        snapshot: &mut MprisSnapshot,
        position: i64,
        on_command: &impl Fn(MediaCommand),
    ) -> (MethodResult, Vec<(&'static str, Value)>) {
        let bad_args = (
            Err(("InvalidArgs", "Invalid property arguments")),
            Vec::new(),
        );
        let Some(Value::String(interface)) = call.body.first() else {
            return bad_args;
        };
        let properties = match interface.as_str() {
            ROOT => root_properties(),
            PLAYER => player_properties(snapshot, position),
            _ => {
                return (
                    Err(("UnknownInterface", "Unknown MPRIS interface")),
                    Vec::new(),
                )
            }
        };
        let result = match (call.text(3), call.body.as_slice()) {
            (Some("GetAll"), [Value::String(_)]) => Ok(vec![dictionary(properties)]),
            (Some("Get"), [Value::String(_), Value::String(name)]) => properties
                .into_iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| vec![Value::Variant(Box::new(value))])
                .ok_or(("UnknownProperty", "Unknown MPRIS property")),
            (Some("Set"), [Value::String(_), Value::String(name), Value::Variant(value)]) => {
                if !properties.iter().any(|(key, _)| *key == name) {
                    Err(("UnknownProperty", "Unknown MPRIS property"))
                } else if interface == PLAYER && matches!(name.as_str(), "Volume" | "Rate") {
                    match (name.as_str(), value.as_ref()) {
                        ("Volume", Value::Double(value)) if value.is_finite() => {
                            let percent = (volume(*value) * 100.0).round() as u8;
                            on_command(MediaCommand::SetVolume(percent));
                            let next = f64::from(percent) / 100.0;
                            let changed = volume(snapshot.volume) != next;
                            snapshot.volume = next;
                            return (
                                Ok(Vec::new()),
                                if changed {
                                    vec![("Volume", Value::Double(next))]
                                } else {
                                    Vec::new()
                                },
                            );
                        }
                        ("Rate", Value::Double(1.0)) => Ok(Vec::new()),
                        _ => Err(("InvalidArgs", "Unsupported property value")),
                    }
                } else {
                    Err(("PropertyReadOnly", "MPRIS property is read-only"))
                }
            }
            _ => return bad_args,
        };
        (result, Vec::new())
    }

    fn handle_call<F>(
        bus: &mut Bus<'_>,
        call: &Message,
        snapshot: &mut MprisSnapshot,
        on_command: &F,
    ) -> io::Result<()>
    where
        F: Fn(MediaCommand) + Send + Sync,
    {
        if call.kind != CALL {
            return Ok(());
        }
        if call.text(1) != Some(PATH) {
            return bus.reply(call, Err(("UnknownObject", "Unknown MPRIS object")));
        }
        let interface = call.text(2).unwrap_or("");
        let member = call.text(3).unwrap_or("");
        if interface == PROPERTIES {
            let (result, changed) =
                property_call(call, snapshot, bus.shared.position.load(Ordering::Relaxed), on_command);
            bus.reply(call, result)?;
            return bus.changed(changed);
        }
        let result = match (interface, member) {
            ("org.freedesktop.DBus.Introspectable", "Introspect") if call.body.is_empty() => {
                Ok(vec![Value::String(INTROSPECTION.into())])
            }
            (ROOT, "Raise" | "Quit") if call.body.is_empty() => Ok(Vec::new()),
            (PLAYER, "Play" | "Pause" | "PlayPause" | "Next" | "Previous" | "Stop") => {
                if !call.body.is_empty() {
                    Err(("InvalidArgs", "This method has no arguments"))
                } else {
                    on_command(match member {
                        "Play" => MediaCommand::Play,
                        "Pause" => MediaCommand::Pause,
                        "PlayPause" => MediaCommand::Toggle,
                        "Next" => MediaCommand::Next,
                        "Previous" => MediaCommand::Previous,
                        _ => MediaCommand::Stop,
                    });
                    Ok(Vec::new())
                }
            }
            // MPRIS requires these methods even when seeking/URI opening is unavailable.
            (PLAYER, "Seek") if matches!(call.body.as_slice(), [Value::I64(_)]) => Ok(Vec::new()),
            (PLAYER, "SetPosition")
                if matches!(call.body.as_slice(), [Value::Path(_), Value::I64(_)]) =>
            {
                Ok(Vec::new())
            }
            (PLAYER, "OpenUri") if matches!(call.body.as_slice(), [Value::String(_)]) => {
                Err(("NotSupported", "URI opening is unavailable"))
            }
            _ => Err(("UnknownMethod", "Unknown MPRIS method or invalid arguments")),
        };
        bus.reply(call, result)
    }

    fn run_worker<F>(
        stream: UnixStream,
        wake: &WakePipe,
        shared: &Shared,
        on_command: &F,
    ) -> io::Result<()>
    where
        F: Fn(MediaCommand) + Send + Sync,
    {
        let mut bus = Bus::new(stream, wake, shared)?;
        bus.register()?;
        let mut snapshot = stopped_snapshot();
        loop {
            if shared.stopped.load(Ordering::Acquire) {
                return Ok(());
            }
            let pending = shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(next) = pending {
                let changed = changed_properties(&snapshot, &next);
                snapshot = next;
                bus.changed(changed)?;
            }
            let call = match bus.pending_calls.pop_front() {
                Some(call) => Some(call),
                None => bus.buffered_message()?,
            };
            if let Some(call) = call {
                handle_call(&mut bus, &call, &mut snapshot, on_command)?;
                continue;
            }
            match bus.poll(libc::POLLIN)? {
                Ready::Wake => {}
                Ready::Socket => bus.read_input()?,
            }
        }
    }

    const INTROSPECTION: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node name="/org/mpris/MediaPlayer2">
  <interface name="org.freedesktop.DBus.Introspectable">
    <method name="Introspect"><arg name="xml_data" type="s" direction="out"/></method>
  </interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get"><arg name="interface_name" type="s" direction="in"/><arg name="property_name" type="s" direction="in"/><arg name="value" type="v" direction="out"/></method>
    <method name="GetAll"><arg name="interface_name" type="s" direction="in"/><arg name="properties" type="a{sv}" direction="out"/></method>
    <method name="Set"><arg name="interface_name" type="s" direction="in"/><arg name="property_name" type="s" direction="in"/><arg name="value" type="v" direction="in"/></method>
    <signal name="PropertiesChanged"><arg name="interface_name" type="s"/><arg name="changed_properties" type="a{sv}"/><arg name="invalidated_properties" type="as"/></signal>
  </interface>
  <interface name="org.mpris.MediaPlayer2">
    <method name="Raise"/><method name="Quit"/>
    <property name="CanQuit" type="b" access="read"/>
    <property name="CanRaise" type="b" access="read"/>
    <property name="HasTrackList" type="b" access="read"/>
    <property name="Identity" type="s" access="read"/>
    <property name="DesktopEntry" type="s" access="read"/>
    <property name="SupportedUriSchemes" type="as" access="read"/>
    <property name="SupportedMimeTypes" type="as" access="read"/>
  </interface>
  <interface name="org.mpris.MediaPlayer2.Player">
    <method name="Next"/><method name="Previous"/><method name="Pause"/>
    <method name="PlayPause"/><method name="Stop"/><method name="Play"/>
    <method name="Seek"><arg name="Offset" type="x" direction="in"/></method>
    <method name="SetPosition"><arg name="TrackId" type="o" direction="in"/><arg name="Position" type="x" direction="in"/></method>
    <method name="OpenUri"><arg name="Uri" type="s" direction="in"/></method>
    <signal name="Seeked"><arg name="Position" type="x"/></signal>
    <property name="PlaybackStatus" type="s" access="read"/>
    <property name="Rate" type="d" access="readwrite"/>
    <property name="Metadata" type="a{sv}" access="read"/>
    <property name="Volume" type="d" access="readwrite"/>
    <property name="Position" type="x" access="read"><annotation name="org.freedesktop.DBus.Property.EmitsChangedSignal" value="false"/></property>
    <property name="MinimumRate" type="d" access="read"/>
    <property name="MaximumRate" type="d" access="read"/>
    <property name="CanGoNext" type="b" access="read"/>
    <property name="CanGoPrevious" type="b" access="read"/>
    <property name="CanPlay" type="b" access="read"/>
    <property name="CanPause" type="b" access="read"/>
    <property name="CanSeek" type="b" access="read"/>
    <property name="CanControl" type="b" access="read"/>
  </interface>
</node>"#;

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc::{self, Receiver};
        use std::time::Duration;

        const TIMEOUT: Duration = Duration::from_secs(3);

        fn snapshot() -> MprisSnapshot {
            MprisSnapshot {
                status: "Playing",
                title: "Nightcall — שיר".into(),
                artist: "Kavinsky".into(),
                art_url: "https://example.test/cover.jpg".into(),
                track_id_seed: "local:/music/a-b.mp3".into(),
                duration_us: 258_000_000,
                position_us: 42_500_000,
                volume: 0.5,
                can_go_next: true,
                can_go_previous: false,
                can_play: true,
                can_pause: true,
            }
        }

        fn shared() -> Arc<Shared> {
            Arc::new(Shared {
                pending: Mutex::new(None),
                position: Arc::new(AtomicI64::new(0)),
                stopped: AtomicBool::new(false),
            })
        }

        fn dict_get<'a>(dictionary: &'a Value, name: &str) -> Option<&'a Value> {
            let Value::Array(element, entries) = dictionary else {
                panic!("not a dictionary")
            };
            assert_eq!(element, "{sv}");
            entries.iter().find_map(|entry| match entry {
                Value::Struct(fields) => match fields.as_slice() {
                    [Value::String(key), Value::Variant(value)] if key == name => {
                        Some(value.as_ref())
                    }
                    _ => None,
                },
                _ => panic!("not a dictionary entry"),
            })
        }

        fn roundtrip(values: &[Value]) {
            let mut writer = Writer::default();
            for value in values {
                writer.value(value).unwrap();
            }
            assert_eq!(
                Reader::new(&writer.0)
                    .body(&body_signature(values))
                    .unwrap(),
                values
            );
        }

        #[test]
        fn parses_paths_escapes_attributes_and_multiple_transports() {
            let cases = [
                (
                    "unix:path=/run/user/1000/bus",
                    BusAddress::Path("/run/user/1000/bus".into()),
                ),
                (
                    "unix:path=/tmp/a%20b%2cb%3Dc%25,gu id=ignored,guid=1234",
                    BusAddress::Path("/tmp/a b,b=c%".into()),
                ),
                (
                    "unix:guid=1234,path=/tmp/session,foo=bar",
                    BusAddress::Path("/tmp/session".into()),
                ),
                (
                    "unix:abstract=/tmp/dbus-test,guid=abcdef",
                    BusAddress::Abstract(b"/tmp/dbus-test".to_vec()),
                ),
                (
                    "tcp:host=localhost,port=123;unix:abstract=a%2Cb%00c",
                    BusAddress::Abstract(b"a,b\0c".to_vec()),
                ),
            ];
            for (address, expected) in cases {
                assert_eq!(
                    bus_addresses(Some(OsStr::new(address)), None),
                    vec![expected]
                );
            }
            assert_eq!(
                bus_addresses(Some(OsStr::new("unix:path=/tmp/%FF")), None),
                vec![BusAddress::Path(PathBuf::from(OsString::from_vec(
                    b"/tmp/\xff".to_vec()
                ))),]
            );
            assert_eq!(
                bus_addresses(Some(OsStr::new("unix:path=/a;unix:abstract=b")), None),
                vec![
                    BusAddress::Path("/a".into()),
                    BusAddress::Abstract(b"b".to_vec()),
                ]
            );
        }

        #[test]
        fn address_fallback_is_available_after_invalid_or_unreachable_addresses() {
            for address in [
                None,
                Some(""),
                Some("tcp:host=localhost"),
                Some("unix:path=%"),
                Some("unix:path=%GG"),
                Some("unix:path=/a%00b"),
                Some("unix:path="),
                Some("unix:path=/a,abstract=b"),
            ] {
                assert_eq!(
                    bus_addresses(address.map(OsStr::new), Some(OsStr::new("/run/user/42"))),
                    vec![BusAddress::Path("/run/user/42/bus".into()),]
                );
            }
            assert_eq!(
                bus_addresses(
                    Some(OsStr::new("unix:path=/missing")),
                    Some(OsStr::new("/runtime"))
                ),
                vec![
                    BusAddress::Path("/missing".into()),
                    BusAddress::Path("/runtime/bus".into()),
                ]
            );
            assert_eq!(
                bus_addresses(
                    Some(OsStr::new("unix:path=/runtime/bus")),
                    Some(OsStr::new("/runtime"))
                )
                .len(),
                1
            );
            assert!(bus_addresses(None, Some(OsStr::new(""))).is_empty());
            assert!(bus_addresses(None, None).is_empty());
        }

        #[test]
        fn connects_to_linux_abstract_namespace_without_a_filesystem_path() {
            let name = format!("flyplayer-mpris-test-{}", std::process::id());
            let listener =
                UnixListener::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap())
                    .unwrap();
            let mut client = connect_address(&BusAddress::Abstract(name.into_bytes())).unwrap();
            let (mut server, _) = listener.accept().unwrap();
            server.set_read_timeout(Some(TIMEOUT)).unwrap();
            client.write_all(b"abstract").unwrap();
            let mut bytes = [0; 8];
            server.read_exact(&mut bytes).unwrap();
            assert_eq!(&bytes, b"abstract");
        }

        #[test]
        fn empty_arrays_always_include_element_alignment() {
            for element in ["{sv}", "(ss)", "x", "t", "d"] {
                let value = Value::Array(element.into(), Vec::new());
                let mut writer = Writer::default();
                writer.value(&value).unwrap();
                assert_eq!(writer.0, vec![0; 8], "a{element}");
                writer.value(&Value::U32(0x1234_5678)).unwrap();
                assert_eq!(&writer.0[8..], &0x1234_5678u32.to_le_bytes());
                assert_eq!(
                    Reader::new(&writer.0)
                        .body(&format!("a{element}u"))
                        .unwrap(),
                    vec![value, Value::U32(0x1234_5678)]
                );
                assert!(Reader::new(&[0; 4]).body(&format!("a{element}")).is_err());
            }
        }

        #[test]
        fn dictionary_byte_length_excludes_leading_element_padding() {
            let dictionary = dictionary(vec![("k", Value::I64(-2))]);
            let mut writer = Writer::default();
            writer.value(&dictionary).unwrap();
            let mut expected = vec![24, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, b'k', 0, 1, b'x', 0];
            expected.resize(24, 0);
            expected.extend_from_slice(&(-2i64).to_le_bytes());
            assert_eq!(writer.0, expected);
            assert_eq!(
                Reader::new(&expected).body("a{sv}").unwrap(),
                vec![dictionary]
            );
        }

        #[test]
        fn scalars_structs_paths_arrays_and_nested_variants_roundtrip_at_every_offset() {
            let values = vec![
                Value::Bool(true),
                Value::I16(-123),
                Value::U16(65535),
                Value::I32(-1234567),
                Value::U32(u32::MAX),
                Value::I64(i64::MIN),
                Value::U64(u64::MAX),
                Value::Double(0.125),
                Value::Path("/org/mpris/MediaPlayer2/track/ab_12".into()),
                Value::Signature("sa{sv}as".into()),
                Value::Fd(3),
                Value::Array(
                    "(ss)".into(),
                    vec![Value::Struct(vec![text("a"), text("שיר")])],
                ),
                Value::Variant(Box::new(dictionary(vec![
                    ("object", Value::Path("/track/42".into())),
                    ("artists", Value::Array("s".into(), vec![text("Artist")])),
                    ("empty", Value::Array("{sv}".into(), Vec::new())),
                    ("nested", Value::Variant(Box::new(Value::U64(99)))),
                ]))),
            ];
            for offset in 0..8 {
                let mut prefixed = vec![Value::Byte(7); offset];
                prefixed.extend_from_slice(&values);
                roundtrip(&prefixed);
            }
        }

        #[test]
        fn header_fields_and_body_are_separately_aligned() {
            let headers = [(1, Value::Path("/".into()))];
            let empty = encode_message(CALL, 0, 9, &headers, &[]).unwrap();
            assert_eq!(&empty[..4], &[b'l', CALL, 0, 1]);
            assert_eq!(&empty[12..16], &10u32.to_le_bytes());
            assert_eq!(empty.len(), 32);
            assert_eq!(&empty[26..32], &[0; 6]);
            let body = vec![Value::I64(123), Value::Array("{sv}".into(), Vec::new())];
            let frame = encode_message(RETURN, 0, 10, &headers, &body).unwrap();
            let header_length = u32::from_le_bytes(frame[12..16].try_into().unwrap()) as usize;
            let start = aligned(16 + header_length, 8);
            assert_eq!(start % 8, 0);
            assert_eq!(&frame[start..start + 8], &123i64.to_le_bytes());
            let decoded = decode_message(&frame).unwrap();
            assert_eq!(decoded.kind, RETURN);
            assert_eq!(decoded.serial, 10);
            assert_eq!(decoded.text(1), Some("/"));
            assert_eq!(decoded.text(8), Some("xa{sv}"));
            assert_eq!(decoded.body, body);
            for length in 0..16 {
                assert_eq!(frame_length(&frame[..length]).unwrap(), None);
            }
            for length in 16..frame.len() {
                assert_eq!(frame_length(&frame[..length]).unwrap(), Some(frame.len()));
                assert!(decode_message(&frame[..length]).is_err());
            }
        }

        #[test]
        fn malformed_lengths_signatures_padding_and_values_are_rejected() {
            for signature in ["a", "{sv}", "()", "a{vv}", "a{svv}", "(", "a{sv", "z"] {
                assert!(validate_signature(signature).is_err(), "{signature}");
            }
            for (signature, bytes) in [
                ("b", vec![2, 0, 0, 0]),
                ("s", vec![255, 255, 255, 255]),
                ("s", vec![1, 0, 0, 0, b'a', 1]),
                ("o", vec![3, 0, 0, 0, b'/', b'a', b'-', 0]),
                ("v", vec![2, b's', b's', 0]),
                ("a{sv}", vec![0, 0, 0, 0, 1, 0, 0, 0]),
            ] {
                assert!(Reader::new(&bytes).body(signature).is_err());
            }
            let mut frame =
                encode_message(CALL, 0, 1, &[(1, Value::Path("/".into()))], &[]).unwrap();
            frame[26] = 1;
            assert!(decode_message(&frame).is_err());
            frame[26] = 0;
            frame[0] = b'B';
            assert!(frame_length(&frame).is_err());
            frame[0] = b'l';
            frame[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(frame_length(&frame).is_err());
            assert!(Writer::default()
                .value(&Value::Path("/bad-path".into()))
                .is_err());
            assert!(Writer::default()
                .value(&Value::String("a\0b".into()))
                .is_err());
        }

        #[test]
        fn metadata_uses_object_paths_microseconds_and_allowed_art_schemes() {
            let mut current = snapshot();
            let value = metadata(&current);
            let Some(Value::Path(track_id)) = dict_get(&value, "mpris:trackid") else {
                panic!("missing object path")
            };
            assert!(valid_path(track_id));
            assert_eq!(
                dict_get(&value, "mpris:length"),
                Some(&Value::I64(258_000_000))
            );
            assert_eq!(
                dict_get(&value, "xesam:artist"),
                Some(&Value::Array("s".into(), vec![text("Kavinsky")]))
            );
            for url in ["http://a/b", "https://a/b", "file:///music/art.jpg"] {
                current.art_url = url.into();
                assert_eq!(
                    dict_get(&metadata(&current), "mpris:artUrl"),
                    Some(&text(url))
                );
            }
            for url in [
                "",
                "/music/art.jpg",
                "ftp://a/b",
                "data:image/png;base64,x",
                "https://a/\0x",
            ] {
                current.art_url = url.into();
                assert!(dict_get(&metadata(&current), "mpris:artUrl").is_none());
            }
            current.title = "a\0b".into();
            current.track_id_seed.clear();
            current.artist.clear();
            for length in [-1, 0] {
                current.duration_us = length;
                let value = metadata(&current);
                assert!(dict_get(&value, "mpris:length").is_none());
                assert_eq!(
                    dict_get(&value, "mpris:trackid"),
                    Some(&Value::Path(
                        "/org/mpris/MediaPlayer2/TrackList/NoTrack".into()
                    ))
                );
                assert_eq!(dict_get(&value, "xesam:title"), Some(&text("ab")));
                roundtrip(&[value]);
            }
            current.track_id_seed = "different".into();
            assert_ne!(
                dict_get(&value, "mpris:trackid"),
                dict_get(&metadata(&current), "mpris:trackid")
            );
        }

        #[test]
        fn snapshot_comparison_ignores_position_and_normalizes_exposed_values() {
            let old = snapshot();
            let mut next = old.clone();
            next.position_us += 1_000_000;
            assert!(changed_properties(&old, &next).is_empty());
            next.status = "Paused";
            next.title = "Changed".into();
            next.volume = 2.0;
            next.can_go_previous = true;
            assert_eq!(
                changed_properties(&old, &next)
                    .iter()
                    .map(|(key, _)| *key)
                    .collect::<Vec<_>>(),
                vec!["PlaybackStatus", "Metadata", "Volume", "CanGoPrevious"]
            );
            for (input, expected) in [
                (f64::NAN, 0.0),
                (f64::NEG_INFINITY, 0.0),
                (-0.5, 0.0),
                (0.3, 0.3),
                (1.5, 1.0),
                (f64::INFINITY, 1.0),
            ] {
                assert_eq!(volume(input), expected);
            }
            next.status = "invalid";
            assert_eq!(player_properties(&next, 0)[0].1, text("Stopped"));
            next.volume = f64::NAN;
            assert!(changed_properties(&next, &next).is_empty());
        }

        fn pipe_readable(wake: &WakePipe) -> bool {
            let mut fd = libc::pollfd {
                fd: wake.read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one live descriptor and its pollfd record; this is a test-only probe.
            unsafe { libc::poll(&mut fd, 1, 0) > 0 }
        }

        #[test]
        fn position_is_only_an_atomic_store_and_snapshots_wake_the_pipe() {
            let mut handle = MprisHandle {
                shared: shared(),
                wake: Some(Arc::new(WakePipe::new().unwrap())),
                worker: None,
            };
            for position in [0, 123, i64::MAX, -1] {
                handle.set_position_us(position);
                assert_eq!(handle.shared.position.load(Ordering::Relaxed), position);
                assert!(!pipe_readable(handle.wake.as_ref().unwrap()));
            }
            handle.update(snapshot());
            assert!(pipe_readable(handle.wake.as_ref().unwrap()));
            assert_eq!(
                handle.shared.position.load(Ordering::Relaxed),
                snapshot().position_us
            );
            assert!(handle.shared.pending.lock().unwrap().is_some());
            let wake = Arc::clone(handle.wake.as_ref().unwrap());
            wake.drain();
            assert!(!pipe_readable(&wake));
            handle.shutdown();
            assert!(pipe_readable(&wake));
            handle.shutdown();
        }

        fn read_line(stream: &mut UnixStream) -> Vec<u8> {
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                bytes.push(byte[0]);
                assert!(bytes.len() < 2048);
            }
            bytes
        }

        fn read_message(stream: &mut UnixStream) -> Message {
            let mut bytes = vec![0; 16];
            stream.read_exact(&mut bytes).unwrap();
            let length = frame_length(&bytes).unwrap().unwrap();
            bytes.resize(length, 0);
            stream.read_exact(&mut bytes[16..]).unwrap();
            decode_message(&bytes).unwrap()
        }

        fn send_message(
            stream: &mut UnixStream,
            kind: u8,
            serial: u32,
            headers: &[(u8, Value)],
            body: &[Value],
        ) {
            let bytes = encode_message(kind, 0, serial, headers, body).unwrap();
            // Deliberately split fixed headers, strings, padding, and body values.
            for fragment in bytes.chunks(3) {
                stream.write_all(fragment).unwrap();
            }
        }

        fn server_reply(stream: &mut UnixStream, call: &Message, body: &[Value]) {
            send_message(
                stream,
                RETURN,
                call.serial + 1000,
                &[(5, Value::U32(call.serial)), (7, text(DBUS))],
                body,
            );
        }

        fn mock_handle() -> (MprisHandle, UnixStream, Receiver<MediaCommand>) {
            let (client, server) = UnixStream::pair().unwrap();
            server.set_read_timeout(Some(TIMEOUT)).unwrap();
            server.set_write_timeout(Some(TIMEOUT)).unwrap();
            let (tx, rx) = mpsc::channel();
            let handle = MprisHandle::spawn(
                move |command| {
                    assert_eq!(thread::current().name(), Some("mpris2"));
                    tx.send(command).unwrap();
                },
                move || Ok(client),
            );
            (handle, server, rx)
        }

        fn mock_auth(stream: &mut UnixStream) {
            // SAFETY: getuid has no arguments or memory preconditions.
            let uid = unsafe { libc::getuid() }.to_string();
            let hex: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
            assert_eq!(
                read_line(stream),
                format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes()
            );
            stream
                .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                .unwrap();
            assert_eq!(read_line(stream), b"BEGIN\r\n");
        }

        fn mock_register(stream: &mut UnixStream, name_taken: bool) {
            mock_auth(stream);
            let hello = read_message(stream);
            assert_eq!(hello.kind, CALL);
            assert_eq!(hello.text(1), Some("/org/freedesktop/DBus"));
            assert_eq!(hello.text(2), Some(DBUS));
            assert_eq!(hello.text(3), Some("Hello"));
            assert_eq!(hello.text(6), Some(DBUS));
            assert!(hello.body.is_empty());
            server_reply(stream, &hello, &[text(":1.42")]);
            // Signals may be interleaved with synchronous bus replies.
            send_message(
                stream,
                SIGNAL,
                80,
                &[
                    (1, Value::Path("/org/freedesktop/DBus".into())),
                    (2, text(DBUS)),
                    (3, text("NameAcquired")),
                ],
                &[text(":1.42")],
            );
            let request = read_message(stream);
            assert_eq!(request.text(3), Some("RequestName"));
            assert_eq!(request.body, vec![text(BUS_NAME), Value::U32(4)]);
            server_reply(
                stream,
                &request,
                &[Value::U32(if name_taken { 3 } else { 1 })],
            );
            if name_taken {
                let request = read_message(stream);
                assert_eq!(request.text(3), Some("RequestName"));
                assert_eq!(
                    request.body,
                    vec![
                        text(&format!("{BUS_NAME}.instance{}", std::process::id())),
                        Value::U32(4)
                    ]
                );
                server_reply(stream, &request, &[Value::U32(1)]);
            }
        }

        fn send_call(
            stream: &mut UnixStream,
            serial: u32,
            interface: &str,
            member: &str,
            body: &[Value],
        ) {
            send_message(
                stream,
                CALL,
                serial,
                &[
                    (1, Value::Path(PATH.into())),
                    (2, text(interface)),
                    (3, text(member)),
                    (7, text(":1.88")),
                ],
                body,
            );
        }

        fn read_reply(stream: &mut UnixStream, serial: u32, kind: u8) -> Message {
            let reply = read_message(stream);
            assert_eq!(reply.kind, kind, "{reply:?}");
            assert_eq!(reply.reply_serial(), Some(serial));
            assert_eq!(reply.text(6), Some(":1.88"));
            reply
        }

        fn read_changed(stream: &mut UnixStream) -> Message {
            let signal = read_message(stream);
            assert_eq!(signal.kind, SIGNAL);
            assert_eq!(signal.text(1), Some(PATH));
            assert_eq!(signal.text(2), Some(PROPERTIES));
            assert_eq!(signal.text(3), Some("PropertiesChanged"));
            assert_eq!(signal.text(8), Some("sa{sv}as"));
            assert_eq!(signal.body[0], text(PLAYER));
            assert_eq!(signal.body[2], Value::Array("s".into(), Vec::new()));
            assert!(dict_get(&signal.body[1], "Position").is_none());
            signal
        }

        #[test]
        fn full_mock_bus_auth_registration_properties_controls_and_signals() {
            let (mut handle, mut server, commands) = mock_handle();
            let mut current = snapshot();
            handle.update(current.clone());
            mock_register(&mut server, false);
            let signal = read_changed(&mut server);
            assert_eq!(
                dict_get(&signal.body[1], "PlaybackStatus"),
                Some(&text("Playing"))
            );
            assert_eq!(
                dict_get(&signal.body[1], "Metadata"),
                Some(&metadata(&current))
            );

            send_call(&mut server, 100, PROPERTIES, "GetAll", &[text(PLAYER)]);
            let reply = read_reply(&mut server, 100, RETURN);
            assert_eq!(reply.text(8), Some("a{sv}"));
            assert_eq!(
                reply.body,
                vec![dictionary(player_properties(&current, current.position_us))]
            );
            send_call(&mut server, 101, PROPERTIES, "GetAll", &[text(ROOT)]);
            assert_eq!(
                read_reply(&mut server, 101, RETURN).body,
                vec![dictionary(root_properties())]
            );

            handle.set_position_us(99_123_456);
            send_call(
                &mut server,
                102,
                PROPERTIES,
                "Get",
                &[text(PLAYER), text("Position")],
            );
            assert_eq!(
                read_reply(&mut server, 102, RETURN).body,
                vec![Value::Variant(Box::new(Value::I64(99_123_456)))]
            );

            for (index, (member, expected)) in [
                ("PlayPause", MediaCommand::Toggle),
                ("Next", MediaCommand::Next),
                ("Play", MediaCommand::Play),
                ("Pause", MediaCommand::Pause),
                ("Previous", MediaCommand::Previous),
                ("Stop", MediaCommand::Stop),
            ]
            .into_iter()
            .enumerate()
            {
                let serial = 110 + index as u32;
                send_call(&mut server, serial, PLAYER, member, &[]);
                assert!(read_reply(&mut server, serial, RETURN).body.is_empty());
                assert_eq!(commands.recv_timeout(TIMEOUT).unwrap(), expected);
            }
            for (index, member) in ["Raise", "Quit"].into_iter().enumerate() {
                let serial = 120 + index as u32;
                send_call(&mut server, serial, ROOT, member, &[]);
                assert!(read_reply(&mut server, serial, RETURN).body.is_empty());
            }
            send_call(
                &mut server,
                122,
                "org.freedesktop.DBus.Introspectable",
                "Introspect",
                &[],
            );
            assert_eq!(
                read_reply(&mut server, 122, RETURN).body,
                vec![text(INTROSPECTION)]
            );

            current.status = "Paused";
            current.title = "New title".into();
            current.volume = 0.75;
            current.can_go_previous = true;
            handle.update(current.clone());
            let changed = read_changed(&mut server);
            assert_eq!(
                changed.body[1],
                dictionary(vec![
                    ("PlaybackStatus", text("Paused")),
                    ("Metadata", metadata(&current)),
                    ("Volume", Value::Double(0.75)),
                    ("CanGoPrevious", Value::Bool(true)),
                ])
            );
            handle.update(current);
            handle.set_position_us(1_234_567);
            // The next frame must be this reply: duplicate updates and atomic
            // position ticks must not have emitted any extra signals.
            send_call(
                &mut server,
                123,
                PROPERTIES,
                "Get",
                &[text(PLAYER), text("Position")],
            );
            assert_eq!(
                read_reply(&mut server, 123, RETURN).body,
                vec![Value::Variant(Box::new(Value::I64(1_234_567)))]
            );
            handle.shutdown();
            assert_eq!(server.read(&mut [0; 1]).unwrap(), 0);
            handle.shutdown();
        }

        #[test]
        fn taken_well_known_name_uses_pid_suffix_and_still_serves_calls() {
            let (mut handle, mut server, _) = mock_handle();
            mock_register(&mut server, true);
            send_call(
                &mut server,
                200,
                PROPERTIES,
                "Get",
                &[text(ROOT), text("Identity")],
            );
            assert_eq!(
                read_reply(&mut server, 200, RETURN).body,
                vec![Value::Variant(Box::new(text("FlyPlayer")))]
            );
            handle.shutdown();
        }

        #[test]
        fn property_set_validates_types_errors_and_emits_volume_changes() {
            let (mut handle, mut server, commands) = mock_handle();
            mock_register(&mut server, false);
            send_call(
                &mut server,
                300,
                PROPERTIES,
                "Set",
                &[
                    text(PLAYER),
                    text("Volume"),
                    Value::Variant(Box::new(Value::Double(-0.5))),
                ],
            );
            assert!(read_reply(&mut server, 300, RETURN).body.is_empty());
            assert_eq!(
                dict_get(&read_changed(&mut server).body[1], "Volume"),
                Some(&Value::Double(0.0))
            );
            send_call(
                &mut server,
                301,
                PROPERTIES,
                "Set",
                &[
                    text(PLAYER),
                    text("Volume"),
                    Value::Variant(Box::new(Value::Double(2.0))),
                ],
            );
            read_reply(&mut server, 301, RETURN);
            assert_eq!(commands.recv_timeout(TIMEOUT).unwrap(), MediaCommand::SetVolume(0));
            assert_eq!(commands.recv_timeout(TIMEOUT).unwrap(), MediaCommand::SetVolume(100));
            assert_eq!(
                dict_get(&read_changed(&mut server).body[1], "Volume"),
                Some(&Value::Double(1.0))
            );
            send_call(
                &mut server,
                302,
                PROPERTIES,
                "Set",
                &[
                    text(PLAYER),
                    text("Rate"),
                    Value::Variant(Box::new(Value::Double(1.0))),
                ],
            );
            read_reply(&mut server, 302, RETURN);

            for (index, (member, body, error)) in [
                (
                    "Set",
                    vec![
                        text(PLAYER),
                        text("Volume"),
                        Value::Variant(Box::new(text("bad"))),
                    ],
                    "InvalidArgs",
                ),
                (
                    "Set",
                    vec![
                        text(PLAYER),
                        text("Rate"),
                        Value::Variant(Box::new(Value::Double(2.0))),
                    ],
                    "InvalidArgs",
                ),
                (
                    "Set",
                    vec![
                        text(PLAYER),
                        text("Position"),
                        Value::Variant(Box::new(Value::I64(1))),
                    ],
                    "PropertyReadOnly",
                ),
                ("Get", vec![text(ROOT), text("Missing")], "UnknownProperty"),
                (
                    "GetAll",
                    vec![text("unknown.Interface")],
                    "UnknownInterface",
                ),
                ("GetAll", vec![], "InvalidArgs"),
            ]
            .into_iter()
            .enumerate()
            {
                let serial = 310 + index as u32;
                send_call(&mut server, serial, PROPERTIES, member, &body);
                let reply = read_reply(&mut server, serial, ERROR);
                assert_eq!(
                    reply.text(4),
                    Some(format!("org.freedesktop.DBus.Error.{error}").as_str())
                );
            }
            handle.shutdown();
        }

        #[test]
        fn no_reply_expected_dispatches_without_sending_a_return() {
            let (mut handle, mut server, commands) = mock_handle();
            mock_register(&mut server, false);
            let bytes = encode_message(
                CALL,
                1,
                400,
                &[
                    (1, Value::Path(PATH.into())),
                    (2, text(PLAYER)),
                    (3, text("PlayPause")),
                    (7, text(":1.88")),
                ],
                &[],
            )
            .unwrap();
            server.write_all(&bytes).unwrap();
            assert_eq!(
                commands.recv_timeout(TIMEOUT).unwrap(),
                MediaCommand::Toggle
            );
            send_call(&mut server, 401, ROOT, "Raise", &[]);
            assert!(read_reply(&mut server, 401, RETURN).body.is_empty());
            handle.shutdown();
        }

        #[test]
        fn shutdown_interrupts_authentication_and_partial_binary_messages() {
            let (mut handle, mut server, _) = mock_handle();
            assert!(read_line(&mut server).starts_with(b"\0AUTH EXTERNAL "));
            handle.shutdown();
            assert_eq!(server.read(&mut [0; 1]).unwrap(), 0);

            let (mut handle, mut server, _) = mock_handle();
            mock_register(&mut server, false);
            server
                .write_all(&[b'l', CALL, 0, 1, 0, 0, 0, 0, 10])
                .unwrap();
            handle.shutdown();
            // Linux may report ECONNRESET when the peer closes with unread input.
            match server.read(&mut [0; 1]) {
                Ok(0) => {}
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                result => panic!("unexpected shutdown result: {result:?}"),
            }
        }

        #[test]
        fn missing_bus_is_a_silent_noop_and_shutdown_is_idempotent() {
            let mut handle = MprisHandle::spawn(
                |_| panic!("unexpected command"),
                || Err(io::ErrorKind::NotFound.into()),
            );
            handle.update(snapshot());
            handle.set_position_us(123);
            handle.shutdown();
            handle.update(snapshot());
            handle.shutdown();
            assert!(handle.worker.is_none());
            assert!(handle.wake.is_none());
        }
    }
}
