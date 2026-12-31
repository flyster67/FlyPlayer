// The desktop controls that consume this API are wired in a separate slice.
#![cfg_attr(not(test), allow(dead_code))]

use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_JAM_RELAY_URL: &str = "https://ntfy.sh";
pub const JAM_DRIFT_THRESHOLD_SECS: f64 = 1.5;

fn unix_time() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

pub fn now_unix_ms() -> u64 {
    unix_time().as_millis() as u64
}

pub fn generate_jam_code() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const ALPHABET: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut seed = (unix_time().as_nanos() as u64)
        .wrapping_add(u64::from(std::process::id()))
        .wrapping_add(COUNTER.fetch_add(1, Ordering::Relaxed));
    let mut code = String::with_capacity(22);
    code.push_str("FPJAM-");
    for _ in 0..16 {
        // SplitMix64
        seed = seed.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^= z >> 31;
        code.push(ALPHABET[(z % 36) as usize] as char);
    }
    code
}

pub fn jam_topic(code: &str) -> String {
    let code = code.trim().to_ascii_lowercase();
    format!(
        "flyplayer-jam-{}",
        code.strip_prefix("fpjam-").unwrap_or(&code)
    )
}

fn http_address(url: &str) -> Option<&str> {
    let (scheme, address) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let authority = address.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    if host.is_empty()
        || host.starts_with(':')
        || host.starts_with("[]")
        || authority.contains(char::is_whitespace)
    {
        return None;
    }
    Some(address)
}

pub fn parse_jam_code(input: &str) -> Option<String> {
    let input = input.trim().to_ascii_uppercase();
    let suffix = if let Some(raw) = input.strip_prefix("FPJAM-") {
        raw
    } else {
        let code = if let Some(path) = input.strip_prefix("FLYPLAYER://JAM/") {
            path
        } else {
            let (page, fragment) = http_address(&input)?.split_once('#')?;
            let path = page.split('?').next()?.trim_end_matches('/');
            if !path.ends_with("/JAM") && !path.ends_with("/JAM.HTML") {
                return None;
            }
            fragment
        };
        let code = code.split('?').next()?.trim_end_matches('/');
        code.strip_prefix("FPJAM-").unwrap_or(code)
    };
    ((8..=32).contains(&suffix.len()) && suffix.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| format!("FPJAM-{suffix}"))
}

pub fn jam_invite_link(code: &str) -> String {
    format!("https://flyster67.github.io/FlyPlayer/jam#{code}")
}

pub fn normalize_relay_url(configured: &str) -> String {
    let url = configured.trim().trim_end_matches('/');
    if http_address(url).is_some() {
        url.to_owned()
    } else {
        DEFAULT_JAM_RELAY_URL.to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct JamPayload {
    pub track_url: String,
    pub title: String,
    pub artist: String,
    pub source: String,
    pub paused: bool,
    pub pos_secs: f64,
    pub updated_at_ms: u64,
    pub host_name: String,
}

// Keep the privacy check at the wire boundary, including for mislabeled file URLs.
impl Serialize for JamPayload {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let share = !crate::is_local_track_source(self.source.trim())
            && http_address(&self.track_url).is_some()
            && !self.track_url.contains(['\\', '\n', '\r']);
        let mut state = serializer.serialize_struct("JamPayload", 8)?;
        state.serialize_field(
            "track_url",
            if share { self.track_url.as_str() } else { "" },
        )?;
        state.serialize_field("title", if share { self.title.as_str() } else { "" })?;
        state.serialize_field("artist", if share { self.artist.as_str() } else { "" })?;
        state.serialize_field("source", if share { self.source.as_str() } else { "" })?;
        state.serialize_field("paused", &(!share || self.paused))?;
        state.serialize_field("pos_secs", &if share { self.pos_secs } else { 0.0 })?;
        state.serialize_field("updated_at_ms", &self.updated_at_ms)?;
        state.serialize_field("host_name", &self.host_name)?;
        state.end()
    }
}

/// Keeps whichever Jam frame has the newer host timestamp (ties prefer incoming).
pub fn select_newer_frame(current: Option<JamPayload>, incoming: JamPayload) -> JamPayload {
    match current {
        Some(prev) if prev.updated_at_ms > incoming.updated_at_ms => prev,
        _ => incoming,
    }
}

pub fn compute_target_position(payload: &JamPayload, now_ms: u64) -> f64 {
    let base = if payload.pos_secs.is_finite() {
        payload.pos_secs.max(0.0)
    } else {
        0.0
    };
    if payload.paused {
        return base;
    }
    let elapsed = now_ms.saturating_sub(payload.updated_at_ms) as f64 / 1000.0;
    let target = base + elapsed;
    if target.is_finite() {
        target.max(0.0)
    } else {
        base
    }
}

pub fn should_nudge_seek(current_pos: f64, target_pos: f64) -> bool {
    if !current_pos.is_finite() || !target_pos.is_finite() {
        return false;
    }
    (current_pos - target_pos).abs() > JAM_DRIFT_THRESHOLD_SECS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JamRole {
    Idle,
    Host,
    Guest,
}

#[derive(Debug, Clone, PartialEq)]
pub enum JamEvent {
    Connected { code: String, role: JamRole },
    State(JamPayload),
    Status(String),
    Error(String),
    Left,
}

struct Room {
    role: JamRole,
    code: String,
    endpoint: String,
    on_event: Box<dyn Fn(JamEvent) + Send + Sync>,
    // Each room starts at generation zero. Bumping it permanently cancels its workers.
    generation: AtomicU64,
}

impl Room {
    fn active(&self) -> bool {
        self.generation.load(Ordering::Acquire) == 0
    }

    fn emit(&self, event: JamEvent) {
        if self.active() {
            (self.on_event)(event);
        }
    }
}

#[derive(Default)]
pub struct JamClient {
    room: Option<Arc<Room>>,
}

impl JamClient {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn role(&self) -> JamRole {
        self.room.as_ref().map_or(JamRole::Idle, |room| room.role)
    }

    pub fn room_code(&self) -> Option<String> {
        self.room.as_ref().map(|room| room.code.clone())
    }

    pub fn is_active(&self) -> bool {
        self.room.is_some()
    }

    fn enter(
        &mut self,
        code: &str,
        relay: &str,
        role: JamRole,
        on_event: impl Fn(JamEvent) + Send + Sync + 'static,
    ) -> Arc<Room> {
        self.leave();
        let room = Arc::new(Room {
            role,
            code: code.to_owned(),
            endpoint: format!("{}/{}", normalize_relay_url(relay), jam_topic(code)),
            on_event: Box::new(on_event),
            generation: AtomicU64::new(0),
        });
        self.room = Some(room.clone());
        room.emit(JamEvent::Connected {
            code: code.to_owned(),
            role,
        });
        room
    }

    pub fn host<F>(&mut self, relay_url: &str, on_event: F) -> String
    where
        F: Fn(JamEvent) + Send + Sync + 'static,
    {
        let code = generate_jam_code();
        self.enter(&code, relay_url, JamRole::Host, on_event);
        code
    }

    pub fn publish(&self, payload: JamPayload) {
        let Some(room) = self.room.as_ref().filter(|r| r.role == JamRole::Host) else {
            return;
        };
        let room = room.clone();
        let _ = thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                let body = serde_json::to_vec(&payload);
                drop(payload);
                if let Ok(body) = body {
                    if room.active() {
                        // ntfy takes the raw body as the topic's message.
                        let _ = ureq::post(&room.endpoint)
                            .timeout(Duration::from_secs(5))
                            .send_bytes(&body);
                    }
                }
                drop(room);
                crate::types::trim_allocator();
            });
    }

    pub fn join<F>(&mut self, input: &str, relay_url: &str, on_event: F) -> Result<String, String>
    where
        F: Fn(JamEvent) + Send + Sync + 'static,
    {
        let code = parse_jam_code(input).ok_or("Invalid Jam code or invite link")?;
        let room = self.enter(&code, relay_url, JamRole::Guest, on_event);
        if let Err(err) = thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                subscribe(&room);
                drop(room);
                crate::types::trim_allocator();
            })
        {
            self.leave();
            return Err(err.to_string());
        }
        Ok(code)
    }

    pub fn leave(&mut self) {
        if let Some(room) = self.room.take() {
            room.generation.fetch_add(1, Ordering::Release);
            (room.on_event)(JamEvent::Left);
            drop(room);
            crate::types::trim_allocator();
        }
    }
}

impl Drop for JamClient {
    fn drop(&mut self) {
        self.leave();
    }
}

fn subscribe(room: &Room) {
    let url = format!("{}/json?since=1", room.endpoint);
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout_write(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(1))
        .build();
    let mut delay = 5;
    let mut retrying = false;
    let mut last_ts: u64 = 0;
    while room.active() {
        match agent.get(&url).call() {
            Ok(response) => {
                if retrying {
                    room.emit(JamEvent::Status("Jam relay reconnected".into()));
                }
                let started = std::time::Instant::now();
                let result = read_stream(room, response.into_reader(), &mut last_ts);
                if started.elapsed() >= Duration::from_secs(10) {
                    delay = 5;
                }
                match result {
                    Ok(()) => {
                        room.emit(JamEvent::Status("Jam relay disconnected; retrying".into()))
                    }
                    Err(e) => room.emit(JamEvent::Error(format!(
                        "Jam stream interrupted: {e}; retrying"
                    ))),
                }
            }
            Err(e) => room.emit(JamEvent::Error(format!(
                "Jam relay unavailable: {e}; retrying"
            ))),
        }
        retrying = true;
        for _ in 0..delay {
            if !room.active() {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        delay = (delay * 2).min(100);
    }
}

fn read_stream(room: &Room, stream: impl Read, last_ts: &mut u64) -> io::Result<()> {
    #[derive(Deserialize)]
    struct Envelope {
        event: String,
        message: Option<String>,
    }

    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    const MAX_LINE: usize = 64 * 1024;
    while room.active() {
        // Preserve partial lines (including split UTF-8) across socket timeouts.
        let mut limited = reader.by_ref().take((MAX_LINE - line.len()) as u64);
        match limited.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        if line.len() == MAX_LINE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Jam event too large",
            ));
        }
        if let Ok(Envelope {
            event,
            message: Some(message),
        }) = serde_json::from_slice(&line)
        {
            if event == "message" {
                if let Ok(payload) = serde_json::from_str::<JamPayload>(&message) {
                    if payload.updated_at_ms >= *last_ts {
                        *last_ts = payload.updated_at_ms;
                        room.emit(JamEvent::State(payload));
                    }
                }
            }
        }
        line.clear();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;

    #[test]
    fn generated_codes_are_unique_and_well_formed() {
        let mut seen = HashSet::new();
        for _ in 0..256 {
            let code = generate_jam_code();
            let suffix = code.strip_prefix("FPJAM-").unwrap();
            assert_eq!(suffix.len(), 16);
            assert!(suffix
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()));
            assert!(seen.insert(code));
        }
        assert!(now_unix_ms() > 0);
    }

    #[test]
    fn topics_and_invites() {
        assert_eq!(jam_topic("  FpJam-ABcd1234 "), "flyplayer-jam-abcd1234");
        assert_eq!(jam_topic("ABcd1234"), "flyplayer-jam-abcd1234");
        assert_eq!(
            jam_invite_link("FPJAM-ABCD1234"),
            "https://flyster67.github.io/FlyPlayer/jam#FPJAM-ABCD1234"
        );
    }

    #[test]
    fn parses_codes_and_links_with_one_prefix() {
        for input in [
            "  fpjam-Abcd1234 ",
            "flyplayer://jam/abcd1234",
            "FlyPlayer://JAM/FPJAM-abcd1234/?from=app",
            "https://example.org/FlyPlayer/jam#abcd1234",
            "https://example.org/jam.html#fpjam-abcd1234",
            "HTTP://example.org/JAM/?a=b#ABCD1234/",
            "http://localhost:8080/jam.html#Abcd1234?src=share",
        ] {
            assert_eq!(
                parse_jam_code(input).as_deref(),
                Some("FPJAM-ABCD1234"),
                "{input}"
            );
        }
        let longest = format!("FPJAM-{}", "A".repeat(32));
        assert_eq!(parse_jam_code(&longest), Some(longest.clone()));
        assert!(parse_jam_code(&format!("{longest}1")).is_none());
        for input in [
            "",
            "abcdefgh",
            "FPJAM-1234567",
            "FPJAM-AB_CD1234",
            "FPJAM-1234567é",
            "FPJAM-FPJAM-ABCD1234",
            "flyplayer://jam/FPJAM-FPJAM-ABCD1234",
            "flyplayer://jam/abcd1234/other",
            "https:///jam#abcd1234",
            "https://example.org/notjam#abcd1234",
            "https://example.org/jam?code=abcd1234",
            "ftp://example.org/jam#abcd1234",
        ] {
            assert_eq!(parse_jam_code(input), None, "{input}");
        }
    }

    #[test]
    fn relay_normalization() {
        for url in [
            "",
            "  ",
            "file:///tmp",
            "ftp://example.org",
            "https://",
            "http:///path",
            "http://:8080",
            "https://?x=1",
        ] {
            assert_eq!(normalize_relay_url(url), DEFAULT_JAM_RELAY_URL);
        }
        assert_eq!(
            normalize_relay_url("  https://example.org/ntfy///  "),
            "https://example.org/ntfy"
        );
        assert_eq!(
            normalize_relay_url("HTTP://localhost:8000/"),
            "HTTP://localhost:8000"
        );
    }

    fn payload() -> JamPayload {
        JamPayload {
            track_url: "https://example.org/song".into(),
            title: "A \"song\"".into(),
            artist: "Zoë".into(),
            source: "Web".into(),
            paused: false,
            pos_secs: 12.5,
            updated_at_ms: 1000,
            host_name: "Ada".into(),
        }
    }

    fn expected_json() -> serde_json::Value {
        json!({
            "track_url": "https://example.org/song", "title": "A \"song\"",
            "artist": "Zoë", "source": "Web", "paused": false, "pos_secs": 12.5,
            "updated_at_ms": 1000, "host_name": "Ada"
        })
    }

    #[test]
    fn nontransferable_jam_tracks_publish_an_empty_pause() {
        for (url, source) in [
            ("/home/me/private.mp3", "Web"),
            (r"C:\private.mp3", "Web"),
            ("file:///private.mp3", "Local"),
            ("content://private", "Web"),
            ("https://private", "local"),
            ("https://private", "TikTok"),
            ("https:///private", "Web"),
            ("", ""),
        ] {
            let state = JamPayload {
                track_url: url.into(),
                source: source.into(),
                title: "private".into(),
                ..payload()
            };
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                json!({
                    "track_url": "", "title": "", "artist": "", "source": "",
                    "paused": true, "pos_secs": 0.0, "updated_at_ms": 1000, "host_name": "Ada"
                })
            );
        }
    }

    #[test]
    fn payload_wire_format() {
        let value = serde_json::to_value(payload()).unwrap();
        assert_eq!(value, expected_json());
        assert_eq!(
            serde_json::from_value::<JamPayload>(value).unwrap(),
            payload()
        );
    }

    #[test]
    fn target_position_accounts_for_clock_skew_and_invalid_values() {
        let mut state = payload();
        assert_eq!(compute_target_position(&state, 3250), 14.75);
        assert_eq!(compute_target_position(&state, 500), 12.5);
        state.paused = true;
        assert_eq!(compute_target_position(&state, 3250), 12.5);
        for pos in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            state.pos_secs = pos;
            state.paused = true;
            assert_eq!(compute_target_position(&state, 2000), 0.0);
            state.paused = false;
            assert_eq!(compute_target_position(&state, 2000), 1.0);
        }
    }

    #[test]
    fn seek_requires_finite_drift_over_threshold() {
        assert!(!should_nudge_seek(1.0, 2.5));
        assert!(!should_nudge_seek(2.49, 1.0));
        assert!(should_nudge_seek(2.51, 1.0));
        assert!(should_nudge_seek(1.0, 2.51));
        for pos in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!should_nudge_seek(pos, 0.0));
            assert!(!should_nudge_seek(0.0, pos));
        }
    }

    #[test]
    fn newer_frame_selection_prefers_incoming_on_ties() {
        let current = payload();
        assert_eq!(select_newer_frame(None, current.clone()), current);
        for timestamp in [999, 1000, 1001] {
            let incoming = JamPayload {
                title: "Incoming".into(),
                updated_at_ms: timestamp,
                ..current.clone()
            };
            let expected = if timestamp < current.updated_at_ms {
                current.clone()
            } else {
                incoming.clone()
            };
            assert_eq!(select_newer_frame(Some(current.clone()), incoming), expected);
        }
    }

    #[test]
    fn guest_stream_preserves_timestamp_order_across_reconnects() {
        let (sender, events) = mpsc::channel();
        let room = Room {
            role: JamRole::Guest,
            code: "FPJAM-ABCD1234EFGH5678".into(),
            endpoint: String::new(),
            on_event: Box::new(move |event| sender.send(event).unwrap()),
            generation: AtomicU64::new(0),
        };
        let mut last_ts = 0;
        for timestamps in [[0, 1000, 999, 1000], [999, 1000, 1001, 1000]] {
            let mut stream = Vec::new();
            for timestamp in timestamps {
                let frame = JamPayload {
                    updated_at_ms: timestamp,
                    ..payload()
                };
                writeln!(stream, "{}", json!({
                    "event": "message",
                    "message": serde_json::to_string(&frame).unwrap(),
                }))
                .unwrap();
            }
            read_stream(&room, stream.as_slice(), &mut last_ts).unwrap();
        }
        assert_eq!(last_ts, 1001);
        let received: Vec<_> = events.try_iter().collect();
        let expected: Vec<_> = [0, 1000, 1000, 1000, 1001]
            .into_iter()
            .map(|timestamp| {
                JamEvent::State(JamPayload {
                    updated_at_ms: timestamp,
                    ..payload()
                })
            })
            .collect();
        assert_eq!(received, expected);
    }

    const WAIT: Duration = Duration::from_secs(5);

    fn request(listener: &TcpListener, expected: &str) -> (TcpStream, String) {
        let (socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let mut reader = BufReader::new(socket);
        let mut headers = reader.by_ref().lines().map(Result::unwrap);
        assert_eq!(headers.next().unwrap(), format!("{expected} HTTP/1.1"));
        let mut size = 0;
        for line in headers.take_while(|line| !line.is_empty()) {
            if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = length.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; size];
        reader.read_exact(&mut body).unwrap();
        (reader.into_inner(), String::from_utf8(body).unwrap())
    }

    #[test]
    fn local_relay_roundtrip_and_leave() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = format!("http://{}", listener.local_addr().unwrap());
        let (tx, events) = mpsc::channel();
        let host_tx = tx.clone();
        let mut host = JamClient::new();
        let code = host.host(&relay, move |event| host_tx.send(event).unwrap());
        assert_eq!(
            events.recv_timeout(WAIT).unwrap(),
            JamEvent::Connected {
                code: code.clone(),
                role: JamRole::Host
            }
        );
        assert!(host.join("invalid", &relay, |_| {}).is_err());
        assert_eq!(host.role(), JamRole::Host);
        assert_eq!(host.room_code(), Some(code.clone()));

        let topic = jam_topic(&code);
        let (posted, ready) = mpsc::channel();
        let (stop, wait_for_leave) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut post, body) = request(&listener, &format!("POST /{topic}"));
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&body).unwrap(),
                expected_json()
            );
            assert_eq!(body, serde_json::to_string(&payload()).unwrap());
            post.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
            posted.send(()).unwrap();
            let (mut stream, _) = request(&listener, &format!("GET /{topic}/json?since=1"));
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n").unwrap();
            for event in ["open", "keepalive", "message"] {
                writeln!(stream, "{}", json!({"event": event, "message": body})).unwrap();
            }
            wait_for_leave.recv_timeout(WAIT).unwrap();
        });
        host.publish(payload());
        ready.recv_timeout(WAIT).unwrap();
        let mut guest = JamClient::default();
        let joined = guest
            .join(&jam_invite_link(&code), &relay, move |event| {
                tx.send(event).unwrap()
            })
            .unwrap();
        assert_eq!(joined, code);
        assert_eq!(
            events.recv_timeout(WAIT).unwrap(),
            JamEvent::Connected {
                code,
                role: JamRole::Guest
            }
        );
        assert_eq!(
            events.recv_timeout(WAIT).unwrap(),
            JamEvent::State(payload())
        );
        for client in [&mut guest, &mut host] {
            assert!(client.is_active());
            client.leave();
            client.leave();
            assert_eq!(client.role(), JamRole::Idle);
            assert_eq!(client.room_code(), None);
            assert!(!client.is_active());
            assert_eq!(events.recv_timeout(WAIT).unwrap(), JamEvent::Left);
        }
        stop.send(()).unwrap();
        server.join().unwrap();
        assert_eq!(
            events.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
