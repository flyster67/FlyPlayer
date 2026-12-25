//! Spotify playlist and album porting: URL parsing, embed fetching, track matching and
//! a small bounded worker pool that maps Spotify tracks to playable tracks.

use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::audio_ffmpeg::read_capped_and_drain;
use crate::search::parse_track_value;
use crate::types::{hide_window, trim_allocator, Track};

const SPOTIFY_ID_LEN: usize = 22;
const STDERR_CAP: usize = 16 * 1024;
pub const UNSUPPORTED_SPOTIFY_MSG: &str =
    "Unsupported Spotify link — paste a public Spotify playlist or album URL or URI";
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
    (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
#[allow(dead_code)]
const MAX_EMBED_BYTES: u64 = 4 * 1024 * 1024;
const UNAVAILABLE_SPOTIFY_MSG: &str =
    "Playlist or album is private or unavailable — use a public link to port";
const MISMATCH_KEYWORDS: &[&str] = &[
    "sped up",
    "slowed",
    "reverb",
    "nightcore",
    "8d",
    "live",
    "cover",
    "karaoke",
    "reaction",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpotifyResourceKind {
    Playlist,
    Album,
}

impl SpotifyResourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Playlist => "playlist",
            Self::Album => "album",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyResource {
    pub kind: SpotifyResourceKind,
    pub id: String,
}

/// Keeps all Spotify inputs out of the generic yt-dlp URL route.
pub fn contains_spotify_link(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    [
        "spotify.com",
        "spotify.link",
        "spoti.fi",
        "spotify:",
        "spotify%3a",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn spotify_urls(raw: &str) -> impl Iterator<Item = ureq::RequestUrl> + '_ {
    raw.split(|ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                '<' | '>' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';'
            )
    })
    .filter(|token| contains_spotify_link(token))
    .filter_map(|token| {
        let token = token.trim_end_matches('.');
        let url = if token.contains("://") {
            token.to_string()
        } else {
            format!("https://{token}")
        };
        ureq::get(&url).request_url().ok()
    })
    .filter(|url| matches!(url.host(), "open.spotify.com" | "spotify.link" | "spoti.fi"))
}

/// Detects short links without making a request on the UI thread.
pub fn extract_spotify_short_url(raw: &str) -> Option<String> {
    spotify_urls(raw)
        .find(|url| {
            matches!(url.host(), "spotify.link" | "spoti.fi")
                && !url.path().trim_matches('/').is_empty()
        })
        .map(|url| url.as_url().to_string())
}

/// Extracts a 22-character Spotify playlist ID from a URL, URI or noisy text.
#[allow(dead_code)]
pub fn extract_spotify_playlist_id(raw: &str) -> Option<String> {
    extract_spotify_resource(raw)
        .filter(|resource| resource.kind == SpotifyResourceKind::Playlist)
        .map(|resource| resource.id)
}

/// Extracts a Spotify playlist or album from a URL, URI or noisy text.
pub fn extract_spotify_resource(raw: &str) -> Option<SpotifyResource> {
    let lower = raw.to_ascii_lowercase();

    for (prefix, kind) in [
        ("spotify:playlist:", SpotifyResourceKind::Playlist),
        ("spotify%3aplaylist%3a", SpotifyResourceKind::Playlist),
        ("spotify:album:", SpotifyResourceKind::Album),
        ("spotify%3aalbum%3a", SpotifyResourceKind::Album),
    ] {
        for (pos, _) in lower.match_indices(prefix) {
            if let Some(id) = take_id(&raw[pos + prefix.len()..]) {
                return Some(SpotifyResource { kind, id });
            }
        }
    }

    for url in spotify_urls(raw).filter(|url| url.host() == "open.spotify.com") {
        let segments = url.path().trim_matches('/').split('/').collect::<Vec<_>>();
        let path = if segments[0].starts_with("intl-") {
            &segments[1..]
        } else {
            &segments[..]
        };
        let (kind, id) = match path {
            ["playlist", id] | ["user", _, "playlist", id] | ["embed", "playlist", id] => {
                (SpotifyResourceKind::Playlist, *id)
            }
            ["album", id] | ["embed", "album", id] => (SpotifyResourceKind::Album, *id),
            _ => continue,
        };
        if id.len() == SPOTIFY_ID_LEN {
            if let Some(id) = take_id(id) {
                return Some(SpotifyResource { kind, id });
            }
        }
    }

    None
}

fn resolve_spotify_resource(agent: &ureq::Agent, input: &str) -> Result<SpotifyResource, String> {
    let input = input.trim();
    if input.len() == SPOTIFY_ID_LEN {
        if let Some(id) = take_id(input) {
            return Ok(SpotifyResource {
                kind: SpotifyResourceKind::Playlist,
                id,
            });
        }
    }
    if let Some(resource) = extract_spotify_resource(input) {
        return Ok(resource);
    }
    let url = extract_spotify_short_url(input).ok_or(UNSUPPORTED_SPOTIFY_MSG)?;
    // ureq follows HTTP redirects; only final Spotify playlist or album URLs are accepted.
    let response = match agent.get(&url).set("User-Agent", USER_AGENT).call() {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(err) => return Err(format!("Failed to resolve Spotify short link: {err}")),
    };
    extract_spotify_resource(response.get_url()).ok_or_else(|| UNSUPPORTED_SPOTIFY_MSG.into())
}

fn take_id(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.len() < SPOTIFY_ID_LEN {
        return None;
    }
    let candidate = &bytes[..SPOTIFY_ID_LEN];
    if !candidate.iter().all(u8::is_ascii_alphanumeric) {
        return None;
    }
    if bytes
        .get(SPOTIFY_ID_LEN)
        .is_some_and(|byte| !byte.is_ascii_whitespace() && !b"/?#\"'<>)],.;}".contains(byte))
    {
        return None;
    }
    Some(String::from_utf8_lossy(candidate).into_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyTrack {
    pub title: String,
    pub artist: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
pub struct SpotifyPlaylistData {
    pub name: String,
    pub tracks: Vec<SpotifyTrack>,
    pub truncated_at_100: bool,
}

/// Parses a playlist's `__NEXT_DATA__` JSON embedded in a Spotify page.
#[allow(dead_code)]
pub fn parse_spotify_embed_html(html: &str) -> Result<SpotifyPlaylistData, String> {
    parse_spotify_embed_html_for_kind(html, SpotifyResourceKind::Playlist)
}

/// Parses a playlist or album's `__NEXT_DATA__` JSON embedded in a Spotify page.
pub fn parse_spotify_embed_html_for_kind(
    html: &str,
    kind: SpotifyResourceKind,
) -> Result<SpotifyPlaylistData, String> {
    parse_spotify_embed_bytes_for_kind(html.as_bytes(), kind)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_next_data_json_bytes(html: &[u8]) -> Option<&[u8]> {
    let marker = find_subslice(html, b"__NEXT_DATA__")?;
    let tag_end = html[marker..].iter().position(|&b| b == b'>')? + marker + 1;
    let script_end = find_subslice(&html[tag_end..], b"</script>")? + tag_end;
    let slice = &html[tag_end..script_end];
    let start = slice.iter().position(|b| !b.is_ascii_whitespace())?;
    let end = slice.iter().rposition(|b| !b.is_ascii_whitespace())?;
    Some(&slice[start..=end])
}

fn parse_spotify_embed_bytes_for_kind(
    html: &[u8],
    kind: SpotifyResourceKind,
) -> Result<SpotifyPlaylistData, String> {
    let private = || UNAVAILABLE_SPOTIFY_MSG.to_string();

    let json_bytes = extract_next_data_json_bytes(html).ok_or_else(private)?;
    let value: Value = serde_json::from_slice(json_bytes).map_err(|_| private())?;
    let entity = find_entity(&value).ok_or_else(private)?;

    let mut name = first_str(entity, &["name", "title"])
        .unwrap_or(match kind {
            SpotifyResourceKind::Playlist => "Spotify Playlist",
            SpotifyResourceKind::Album => "Spotify Album",
        })
        .to_string();
    let album_artist = if kind == SpotifyResourceKind::Album {
        artist_text(entity).unwrap_or_default()
    } else {
        String::new()
    };
    if !album_artist.is_empty() {
        name = format!("{name} — {album_artist}");
    }
    let fallback_artist = if kind == SpotifyResourceKind::Album {
        artist_names(entity)
            .next()
            .map(str::to_owned)
            .or_else(|| {
                album_artist
                    .split(',')
                    .next()
                    .map(str::trim)
                    .filter(|artist| !artist.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    let raw_tracks = entity
        .get("trackList")
        .and_then(Value::as_array)
        .ok_or_else(private)?;

    let mut tracks = Vec::with_capacity(raw_tracks.len());
    for item in raw_tracks {
        let title = first_str(item, &["title", "name"]).unwrap_or("");
        if title.is_empty() {
            continue;
        }
        let artist = artist_text(item).unwrap_or_else(|| fallback_artist.clone());
        tracks.push(SpotifyTrack {
            title: title.to_string(),
            artist,
            duration_ms: duration_ms(item),
        });
    }

    if tracks.is_empty() {
        return Err(private());
    }

    let total_count = first_u64(entity, &["totalCount", "trackCount"]);
    let truncated_at_100 =
        tracks.len() >= 100 || total_count.is_some_and(|total| total > tracks.len() as u64);

    Ok(SpotifyPlaylistData {
        name,
        tracks,
        truncated_at_100,
    })
}

fn find_entity(value: &Value) -> Option<&Value> {
    if value.get("trackList").and_then(Value::as_array).is_some() {
        return Some(value);
    }
    match value {
        Value::Object(map) => map.values().find_map(find_entity),
        Value::Array(items) => items.iter().find_map(find_entity),
        _ => None,
    }
}

fn first_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    })
}

fn first_u64(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_u64))
}

fn artist_text(item: &Value) -> Option<String> {
    first_str(item, &["subtitle", "artist"])
        .map(|s| s.replace('\u{00a0}', " "))
        .or_else(|| joined_artists(item))
}

fn artist_names(item: &Value) -> impl Iterator<Item = &str> {
    item.get("artists")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|artist| {
            artist
                .as_str()
                .or_else(|| artist.get("name").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn joined_artists(item: &Value) -> Option<String> {
    let names: Vec<_> = artist_names(item).collect();
    (!names.is_empty()).then(|| names.join(", "))
}

fn duration_ms(item: &Value) -> u64 {
    for key in ["duration_ms", "duration"] {
        let Some(value) = item.get(key) else {
            continue;
        };
        if let Some(number) = value.as_u64() {
            return number;
        }
        if let Some(number) = value.as_f64() {
            return number.max(0.0) as u64;
        }
        if let Some(text) = value.as_str() {
            if let Ok(number) = text.trim().parse::<u64>() {
                return number;
            }
            if let Some(ms) = parse_clock(text) {
                return ms;
            }
        }
    }
    0
}

fn parse_clock(text: &str) -> Option<u64> {
    let mut parts = text.trim().split(':');
    let minutes: u64 = parts.next()?.parse().ok()?;
    let seconds: u64 = parts.next()?.parse().ok()?;
    Some((minutes * 60 + seconds) * 1000)
}

/// Resolves a playlist ID, playlist/album URL or short link and fetches its embed page.
/// All HTTP requests must run on the import's background thread.
#[allow(dead_code)]
pub fn fetch_spotify_playlist(input: &str) -> Result<SpotifyPlaylistData, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(20))
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(10))
        .timeout_write(Duration::from_secs(10))
        .build();
    let resource = resolve_spotify_resource(&agent, input)?;
    let url = format!(
        "https://open.spotify.com/embed/{}/{}",
        resource.kind.as_str(),
        resource.id
    );

    let response = agent
        .get(&url)
        .set("User-Agent", USER_AGENT)
        .set("Accept", "text/html,application/xhtml+xml")
        .call();

    let response = match response {
        Ok(response) => response,
        Err(ureq::Error::Status(code, _)) if matches!(code, 401 | 403 | 404) => {
            return Err(UNAVAILABLE_SPOTIFY_MSG.into());
        }
        Err(ureq::Error::Status(code, _)) => {
            return Err(format!("Spotify returned HTTP {code}"));
        }
        Err(ureq::Error::Transport(err)) => {
            return Err(format!("Failed to reach Spotify: {err}"));
        }
    };

    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_EMBED_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("Failed to read Spotify response: {err}"))?;
    let result = parse_spotify_embed_bytes_for_kind(&bytes, resource.kind);
    drop(bytes);
    trim_allocator();
    result
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub track: Track,
    pub uploader: String,
}

pub const MIN_CONFIDENCE_SCORE: i32 = 35;
#[allow(dead_code)]
pub const CONCURRENCY: usize = 3;

/// Scores a search result against a Spotify track. Higher is better.
pub fn score_candidate(target: &SpotifyTrack, cand: &Candidate) -> i32 {
    if cand.track.duration > 0 && cand.track.duration < 35 && target.duration_ms >= 45_000 {
        return -1000;
    }

    let target_title = normalize_text(&target.title);
    let target_artist = normalize_text(&target.artist);
    let cand_title = normalize_text(&cand.track.title);
    let cand_artist = normalize_text(&cand.track.artist);
    let uploader = normalize_text(&cand.uploader);

    let mut score = 0;

    let target_title_tokens = tokens(&target_title);
    let cand_title_tokens = tokens(&cand_title);
    if !target_title_tokens.is_empty() {
        let common = target_title_tokens
            .iter()
            .filter(|token| cand_title_tokens.contains(token))
            .count();
        score += (common as i32 * 10).min(30);
        if target_title_tokens
            .iter()
            .all(|token| cand_title_tokens.contains(token))
        {
            score += 15;
        }
    }

    if !target_artist.is_empty() {
        let haystack = format!("{cand_artist} {uploader}");
        let haystack_tokens = tokens(&haystack);
        let target_artist_tokens = tokens(&target_artist);
        let common = target_artist_tokens
            .iter()
            .filter(|token| haystack_tokens.contains(token))
            .count();
        score += (common as i32 * 8).min(16);
        if haystack.contains(&target_artist) {
            score += 10;
        }
    }

    if target.duration_ms > 0 && cand.track.duration > 0 {
        let diff = (cand.track.duration as i64 * 1000 - target.duration_ms as i64).abs();
        score += if diff <= 8_000 {
            25
        } else if diff <= 15_000 {
            12
        } else if diff > 45_000 {
            -20
        } else {
            0
        };
    }

    let cand_text = format!("{} {}", cand.track.title, cand.uploader);
    let target_text = target.title.to_lowercase();
    for keyword in MISMATCH_KEYWORDS {
        if has_keyword(&cand_text, keyword) && !has_keyword(&target_text, keyword) {
            score -= 50;
        }
    }

    let uploader_lower = cand.uploader.to_lowercase();
    let title_lower = cand.track.title.to_lowercase();
    if uploader_lower.contains("- topic")
        || uploader_lower.contains("topic")
        || title_lower.contains("official audio")
        || uploader_lower.contains("official audio")
    {
        score += 8;
    }

    score
}

fn normalize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut bracket_depth = 0usize;

    for ch in input.chars() {
        match ch {
            '(' | '[' => bracket_depth += 1,
            ')' | ']' => bracket_depth = bracket_depth.saturating_sub(1),
            _ if bracket_depth > 0 => {}
            _ if ch.is_alphanumeric() => out.extend(ch.to_lowercase()),
            _ => out.push(' '),
        }
    }

    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tokens(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}

fn has_keyword(text: &str, keyword: &str) -> bool {
    let normalized = text
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>();
    let padded = format!(
        " {} ",
        normalized.split_whitespace().collect::<Vec<_>>().join(" ")
    );
    padded.contains(&format!(" {keyword} "))
}

/// Matches one Spotify track using YouTube first, then SoundCloud when needed.
pub fn match_spotify_track_with<F>(target: &SpotifyTrack, mut runner: F) -> Option<Track>
where
    F: FnMut(&str, &str) -> Vec<Candidate>,
{
    let youtube_query = build_query("ytsearch4:", target, true);
    if let Some(track) = best_match(target, runner(&youtube_query, "YouTube")) {
        return Some(track);
    }

    let soundcloud_query = build_query("scsearch4:", target, false);
    best_match(target, runner(&soundcloud_query, "SoundCloud"))
}

fn build_query(prefix: &str, target: &SpotifyTrack, with_audio: bool) -> String {
    let mut query = String::from(prefix);
    let artist = target.artist.trim();
    if !artist.is_empty() {
        query.push_str(artist);
        query.push(' ');
    }
    query.push_str(target.title.trim());
    if with_audio {
        query.push_str(" audio");
    }
    query
}

fn best_match(target: &SpotifyTrack, candidates: Vec<Candidate>) -> Option<Track> {
    let mut best: Option<(i32, Track)> = None;
    for candidate in candidates {
        let score = score_candidate(target, &candidate);
        if score >= MIN_CONFIDENCE_SCORE
            && best
                .as_ref()
                .is_none_or(|(best_score, _)| score > *best_score)
        {
            best = Some((score, candidate.track));
        }
    }
    best.map(|(_, track)| track)
}

/// Runs a flat yt-dlp search and turns each JSON line into a candidate.
#[allow(dead_code)]
pub fn run_yt_dlp_search(query: &str, source_str: &str) -> Vec<Candidate> {
    let mut command = Command::new("yt-dlp");
    hide_window(&mut command);
    let Ok(mut child) = command
        .args([
            "--flat-playlist",
            "-j",
            "--no-warnings",
            "--socket-timeout",
            "10",
            query,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return Vec::new();
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    std::thread::scope(|scope| {
        let stderr_handle = std::thread::Builder::new()
            .name("sp-ytdlp-stderr".into())
            .stack_size(128 * 1024)
            .spawn_scoped(scope, move || {
                if let Some(pipe) = stderr {
                    let _ = read_capped_and_drain(pipe, STDERR_CAP);
                }
            })
            .ok();

        let mut candidates = Vec::new();
        if let Some(stdout) = stdout {
            let mut reader = BufReader::new(stdout);
            let mut line_buf = Vec::new();
            loop {
                line_buf.clear();
                match reader.read_until(b'\n', &mut line_buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&line_buf);
                        let line = text.trim();
                        if line.is_empty() {
                            continue;
                        }
                        let Ok(value) = serde_json::from_str::<Value>(line) else {
                            continue;
                        };
                        let Some(track) = parse_track_value(&value, source_str) else {
                            continue;
                        };
                        let uploader = ["uploader", "channel", "creator", "uploader_id"]
                            .iter()
                            .find_map(|key| value.get(*key).and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|name| !name.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| track.artist.clone());
                        candidates.push(Candidate { track, uploader });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
        let status = child.wait();
        if let Some(handle) = stderr_handle {
            let _ = handle.join();
        }
        if !status.is_ok_and(|s| s.success()) {
            return Vec::new();
        }
        candidates
    })
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PortResult {
    pub playlist_name: String,
    pub tracks: Vec<Track>,
    pub failed: Vec<String>,
    pub total: usize,
    pub truncated_at_100: bool,
    pub cancelled: bool,
}

/// Ports a Spotify playlist or album with three staggered workers while keeping
/// the original track order.
#[allow(dead_code)]
pub fn port_spotify_playlist<P>(
    input: &str,
    cancel: Arc<AtomicBool>,
    on_progress: P,
) -> Result<PortResult, String>
where
    P: Fn(&str, usize, usize) + Send + Sync,
{
    let SpotifyPlaylistData {
        name,
        tracks: targets,
        truncated_at_100,
    } = fetch_spotify_playlist(input)?;

    let total = targets.len();
    on_progress(&name, 0, total);

    let results = Mutex::new(vec![None; total]);
    let failures = Mutex::new(vec![None; total]);
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);

    std::thread::scope(|scope| {
        for worker in 0..CONCURRENCY {
            let results = &results;
            let failures = &failures;
            let next = &next;
            let done = &done;
            let cancel = &cancel;
            let targets = &targets;
            let on_progress = &on_progress;
            let name = name.as_str();

            scope.spawn(move || {
                if worker > 0 {
                    std::thread::sleep(Duration::from_millis(150 * worker as u64));
                }

                loop {
                    if cancel.load(Ordering::SeqCst) {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    if index >= targets.len() || cancel.load(Ordering::SeqCst) {
                        break;
                    }

                    let target = &targets[index];
                    let matched = match_spotify_track_with(target, run_yt_dlp_search);
                    match matched {
                        Some(track) => {
                            if let Ok(mut guard) = results.lock() {
                                guard[index] = Some(track);
                            }
                        }
                        None => {
                            if let Ok(mut guard) = failures.lock() {
                                guard[index] = Some(failure_label(target));
                            }
                        }
                    }

                    let completed = done.fetch_add(1, Ordering::SeqCst) + 1;
                    on_progress(name, completed, total);
                }
            });
        }
    });

    let cancelled = cancel.load(Ordering::SeqCst);
    let tracks = results
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .into_iter()
        .flatten()
        .collect();
    let failed = failures
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .into_iter()
        .flatten()
        .collect();

    trim_allocator();

    Ok(PortResult {
        playlist_name: name,
        tracks,
        failed,
        total,
        truncated_at_100,
        cancelled,
    })
}

fn failure_label(target: &SpotifyTrack) -> String {
    format!("{} — {}", target.artist, target.title)
}

/// Returns `base`, or `base (2)`, `base (3)`, ... when already taken.
#[allow(dead_code)]
pub fn unique_playlist_name(base: &str, existing_names: &[String]) -> String {
    let base = {
        let trimmed = base.trim();
        if trimmed.is_empty() {
            "Spotify Playlist"
        } else {
            trimmed
        }
    };

    if !existing_names.iter().any(|name| name == base) {
        return base.to_string();
    }

    let mut suffix = 2;
    loop {
        let candidate = format!("{base} ({suffix})");
        if !existing_names.iter().any(|name| name == &candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "37i9dQZF1DXcBWIGoYBM5M";
    const ALBUM_ID: &str = "6s84u2TUpR3wdUv4NgKA2j";

    fn spotify_track(title: &str, artist: &str, duration_ms: u64) -> SpotifyTrack {
        SpotifyTrack {
            title: title.into(),
            artist: artist.into(),
            duration_ms,
        }
    }

    fn candidate(title: &str, artist: &str, duration: i32, uploader: &str) -> Candidate {
        Candidate {
            track: Track {
                id: "id".into(),
                title: title.into(),
                artist: artist.into(),
                url: "https://example.com/track".into(),
                art_url: String::new(),
                duration,
                source: "YouTube".into(),
                ..Track::default()
            },
            uploader: uploader.into(),
        }
    }

    fn embed_html(name: &str, tracks_json: &str, total_count: u64) -> String {
        let tracks: Value = serde_json::from_str(&format!("[{tracks_json}]"))
            .expect("test tracks must be valid JSON");
        embed_entity_html(serde_json::json!({
            "name": name,
            "trackList": tracks,
            "totalCount": total_count,
        }))
    }

    fn embed_entity_html(entity: Value) -> String {
        let json = serde_json::json!({
            "props": {"pageProps": {"state": {"data": {"entity": entity}}}}
        });
        format!(
            r#"<html><body><script id="__NEXT_DATA__" type="application/json">{json}</script></body></html>"#
        )
    }

    fn track_json(title: &str, artist: &str, duration_ms: u64) -> String {
        format!(r#"{{"title":"{title}","subtitle":"{artist}","duration":{duration_ms}}}"#)
    }

    #[test]
    fn extracts_spotify_playlist_ids_from_urls_and_noise() {
        let cases = [
            format!("https://open.spotify.com/playlist/{ID}"),
            format!("https://open.spotify.com/playlist/{ID}?si=abc123"),
            format!("https://open.spotify.com/playlist/{ID}/"),
            format!("https://open.spotify.com/intl-en/playlist/{ID}?si=abc#frag"),
            format!("https://open.spotify.com/intl-de/playlist/{ID}/?si=abc"),
            format!("https://open.spotify.com/user/alice/playlist/{ID}?si=abc"),
            format!("https://open.spotify.com/user/playlist/playlist/{ID}/"),
            format!("https://open.spotify.com/embed/playlist/{ID}"),
            format!("https://open.spotify.com/intl-en/embed/playlist/{ID}/?si=abc"),
            format!("open.spotify.com/playlist/{ID}"),
            format!("HTTPS://OPEN.SPOTIFY.COM/playlist/{ID}"),
            format!("spotify:playlist:{ID}"),
            format!("spotify%3Aplaylist%3A{ID}"),
            format!("listen to this: https://open.spotify.com/playlist/{ID}?si=x thanks"),
            format!("blah spotify:playlist:{ID} blah"),
        ];

        for text in cases {
            assert_eq!(extract_spotify_playlist_id(&text).as_deref(), Some(ID));
            assert_eq!(
                extract_spotify_resource(&text),
                Some(SpotifyResource {
                    kind: SpotifyResourceKind::Playlist,
                    id: ID.into(),
                }),
                "{text}"
            );
        }

        assert_eq!(
            extract_spotify_playlist_id("https://open.spotify.com/track/abc"),
            None
        );
        assert_eq!(extract_spotify_playlist_id("no spotify here"), None);
    }

    #[test]
    fn extracts_spotify_albums_from_urls_uris_and_noise() {
        for text in [
            format!("https://open.spotify.com/album/{ALBUM_ID}"),
            format!("https://open.spotify.com/album/{ALBUM_ID}?si=abc123"),
            format!("https://open.spotify.com/album/{ALBUM_ID}/"),
            format!("https://open.spotify.com/intl-en/album/{ALBUM_ID}/?si=abc#frag"),
            format!("https://open.spotify.com/intl-de/album/{ALBUM_ID}"),
            format!("https://open.spotify.com/embed/album/{ALBUM_ID}?si=abc"),
            format!("https://open.spotify.com/intl-en/embed/album/{ALBUM_ID}/"),
            format!("open.spotify.com/album/{ALBUM_ID}"),
            format!("HTTPS://OPEN.SPOTIFY.COM/album/{ALBUM_ID}"),
            format!("spotify:album:{ALBUM_ID}"),
            format!("spotify%3Aalbum%3A{ALBUM_ID}"),
            format!("spotify%3aalbum%3a{ALBUM_ID}"),
            format!("listen to [this](https://open.spotify.com/album/{ALBUM_ID}?si=x)."),
            format!("blah spotify:album:{ALBUM_ID} blah"),
        ] {
            assert_eq!(
                extract_spotify_resource(&text),
                Some(SpotifyResource {
                    kind: SpotifyResourceKind::Album,
                    id: ALBUM_ID.into(),
                }),
                "{text}"
            );
            assert_eq!(extract_spotify_playlist_id(&text), None);
            assert!(contains_spotify_link(&text));
        }
    }

    #[test]
    fn rejects_invalid_spotify_resources() {
        for text in [
            format!("https://notspotify.com/album/{ALBUM_ID}"),
            format!("https://open.spotify.com.example.com/album/{ALBUM_ID}"),
            format!("https://example.com/album/{ALBUM_ID}"),
            format!("https://open.spotify.com/track/{ALBUM_ID}"),
            format!("https://open.spotify.com/album/{ALBUM_ID}extra"),
            format!("https://open.spotify.com/album/{ALBUM_ID}-extra"),
            format!("https://open.spotify.com/album/{ALBUM_ID}/track"),
            format!("https://open.spotify.com/user/alice/album/{ALBUM_ID}"),
            format!("spotify:album:{ALBUM_ID}extra"),
            "spotify%3aalbum%3ainvalid".into(),
            "https://open.spotify.com/album/invalid".into(),
            "no spotify here".into(),
        ] {
            assert_eq!(extract_spotify_resource(&text), None, "{text}");
        }
    }

    #[test]
    fn rejects_invalid_spotify_playlist_ids_and_hosts() {
        for text in [
            format!("https://notspotify.com/playlist/{ID}"),
            format!("https://open.spotify.com.example.com/playlist/{ID}"),
            format!("https://example.com/playlist/{ID}"),
            format!("https://open.spotify.com/track/{ID}"),
            format!("https://open.spotify.com/album/{ID}"),
            format!("https://open.spotify.com/playlist/{ID}extra"),
            format!("https://open.spotify.com/playlist/{ID}-extra"),
            format!("https://open.spotify.com/track/playlist/{ID}"),
        ] {
            assert_eq!(extract_spotify_playlist_id(&text), None, "{text}");
        }
    }

    #[test]
    fn detects_spotify_short_links_without_fetching() {
        for host in ["spotify.link", "spoti.fi"] {
            let url = format!("https://{host}/AbC123?si=test");
            assert_eq!(
                extract_spotify_short_url(&format!("listen: <{url}>")),
                Some(url)
            );
            assert!(extract_spotify_short_url(&format!("https://{host}/")).is_none());
            assert!(
                extract_spotify_short_url(&format!("https://{host}.example.com/abc")).is_none()
            );
        }
    }

    #[test]
    fn resolves_spotify_short_redirects_and_rejects_other_resources() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;

        for host in ["spotify.link", "spoti.fi"] {
            for (path, kind) in [
                ("intl-en/playlist", Some(SpotifyResourceKind::Playlist)),
                ("user/alice/playlist", Some(SpotifyResourceKind::Playlist)),
                ("album", Some(SpotifyResourceKind::Album)),
                ("intl-en/album", Some(SpotifyResourceKind::Album)),
                ("embed/album", Some(SpotifyResourceKind::Album)),
                ("track", None),
                ("artist", None),
            ] {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let destination = format!(
                    "http://open.spotify.com:{}/{path}/{ID}/?si=test",
                    addr.port()
                );
                let (finished_tx, finished_rx) = mpsc::channel();
                let server = std::thread::spawn(move || {
                    for response in [
                        format!("HTTP/1.1 302 Found\r\nLocation: {destination}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                    ] {
                        let (mut stream, _) = listener.accept().unwrap();
                        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        for line in BufReader::new(&stream).lines() {
                            if line.unwrap().is_empty() {
                                break;
                            }
                        }
                        stream.write_all(response.as_bytes()).unwrap();
                    }
                    finished_tx.send(()).unwrap();
                });
                let agent = ureq::AgentBuilder::new()
                    .try_proxy_from_env(false)
                    .timeout(Duration::from_secs(2))
                    .resolver(move |_: &str| Ok(vec![addr]))
                    .build();
                let result = resolve_spotify_resource(&agent, &format!("http://{host}/abc"));
                finished_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                server.join().unwrap();
                assert_eq!(
                    result,
                    kind.map(|kind| SpotifyResource {
                        kind,
                        id: ID.into()
                    })
                    .ok_or_else(|| UNSUPPORTED_SPOTIFY_MSG.to_string()),
                    "{host}/{path}"
                );
            }
        }
    }

    #[test]
    fn parses_embed_next_data_with_name_tracks_and_durations() {
        let tracks = [
            track_json("Midnight City", "M83", 243000),
            track_json("Outro", "M83", 180500),
        ]
        .join(",");
        let html = embed_html("Hurry Up, We're Dreaming", &tracks, 2);

        let parsed = parse_spotify_embed_html(&html).unwrap();
        assert_eq!(parsed.name, "Hurry Up, We're Dreaming");
        assert_eq!(parsed.tracks.len(), 2);
        assert_eq!(
            parsed.tracks[0],
            spotify_track("Midnight City", "M83", 243000)
        );
        assert_eq!(parsed.tracks[1], spotify_track("Outro", "M83", 180500));
        assert!(!parsed.truncated_at_100);
    }

    #[test]
    fn parses_album_name_order_durations_and_artist_fallback() {
        for (metadata, suffix) in [
            (serde_json::json!({"subtitle": " M83 "}), "M83"),
            (serde_json::json!({"artist": "M83"}), "M83"),
            (
                serde_json::json!({"subtitle": "", "artists": [{"name": "M83"}]}),
                "M83",
            ),
            (
                serde_json::json!({"artists": ["", " M83 ", {"name": "Guest"}]}),
                "M83, Guest",
            ),
        ] {
            let mut entity = serde_json::json!({
                "name": "Hurry Up, We're Dreaming",
                "trackList": [
                    {"title": "Midnight City", "subtitle": "", "artist": " ", "artists": [], "duration": 243000},
                    {"title": "Outro", "subtitle": "Guest", "duration": "3:00"},
                    {"title": "Intro", "artists": [{"name": "Guest One"}, "Guest Two"], "duration": 90000},
                ],
            });
            entity
                .as_object_mut()
                .unwrap()
                .extend(metadata.as_object().unwrap().clone());
            let html = embed_entity_html(entity);
            let parsed =
                parse_spotify_embed_html_for_kind(&html, SpotifyResourceKind::Album).unwrap();

            assert_eq!(parsed.name, format!("Hurry Up, We're Dreaming — {suffix}"));
            assert_eq!(
                parsed.tracks,
                vec![
                    spotify_track("Midnight City", "M83", 243000),
                    spotify_track("Outro", "Guest", 180000),
                    spotify_track("Intro", "Guest One, Guest Two", 90000),
                ]
            );
            assert!(!parsed.truncated_at_100);
            assert_eq!(
                build_query("ytsearch4:", &parsed.tracks[0], true),
                "ytsearch4:M83 Midnight City audio"
            );
            assert_eq!(
                unique_playlist_name(&parsed.name, &[parsed.name.clone()]),
                format!("{} (2)", parsed.name)
            );

            let playlist = parse_spotify_embed_html(&html).unwrap();
            assert_eq!(playlist.name, "Hurry Up, We're Dreaming");
            assert!(playlist.tracks[0].artist.is_empty());
        }
    }

    #[test]
    fn album_name_omits_separator_when_artist_is_empty() {
        let html = embed_entity_html(serde_json::json!({
            "name": "Unknown Album",
            "subtitle": " ",
            "artist": "",
            "artists": [{"name": " "}],
            "trackList": [{"title": "Song", "subtitle": "", "duration": 120000}],
        }));
        let parsed = parse_spotify_embed_html_for_kind(&html, SpotifyResourceKind::Album).unwrap();
        assert_eq!(parsed.name, "Unknown Album");
        assert_eq!(parsed.tracks, vec![spotify_track("Song", "", 120000)]);
    }

    #[test]
    fn embed_parser_marks_private_empty_and_truncated_playlists() {
        let private = parse_spotify_embed_html("<html><body>nope</body></html>").unwrap_err();
        assert_eq!(private, UNAVAILABLE_SPOTIFY_MSG);

        let empty = parse_spotify_embed_html(&embed_html("Empty", "", 0)).unwrap_err();
        assert_eq!(empty, UNAVAILABLE_SPOTIFY_MSG);

        let many = (0..100)
            .map(|i| track_json(&format!("Song {i}"), "Artist", 200000))
            .collect::<Vec<_>>()
            .join(",");
        let capped = parse_spotify_embed_html(&embed_html("Long", &many, 100)).unwrap();
        assert!(capped.truncated_at_100);

        let partial =
            parse_spotify_embed_html(&embed_html("Partial", &track_json("A", "B", 1), 150))
                .unwrap();
        assert!(partial.truncated_at_100);
    }

    #[test]
    fn scoring_prefers_exact_duration_and_official_audio() {
        let target = spotify_track("Midnight City", "M83", 243000);

        let official = candidate(
            "M83 - Midnight City (Official Audio)",
            "M83",
            243,
            "M83 - Topic",
        );
        let sped_up = candidate(
            "M83 - Midnight City (Sped Up)",
            "Sped Up Nation",
            243,
            "Sped Up Nation",
        );
        let live = candidate("M83 - Midnight City (Live)", "M83", 243, "M83");
        let preview = candidate("Midnight City (Go+ 30s preview)", "M83", 30, "M83");
        let wrong_length = candidate("M83 - Midnight City", "M83", 180, "M83");

        let official_score = score_candidate(&target, &official);
        assert!(official_score >= MIN_CONFIDENCE_SCORE);
        assert!(official_score > score_candidate(&target, &sped_up));
        assert!(official_score > score_candidate(&target, &live));
        assert!(official_score > score_candidate(&target, &wrong_length));
        assert_eq!(score_candidate(&target, &preview), -1000);
    }

    #[test]
    fn live_is_allowed_when_the_spotify_title_says_live() {
        let target = spotify_track("Midnight City - Live", "M83", 243000);
        let live = candidate("M83 - Midnight City (Live)", "M83", 243, "M83");
        assert!(score_candidate(&target, &live) >= MIN_CONFIDENCE_SCORE);

        let bracketed = spotify_track("Midnight City (Live)", "M83", 243000);
        assert!(score_candidate(&bracketed, &live) >= MIN_CONFIDENCE_SCORE);
    }

    #[test]
    fn falls_back_to_soundcloud_and_records_failed_labels() {
        let target = spotify_track("Midnight City", "M83", 243000);
        let mut queries = Vec::new();

        let matched = match_spotify_track_with(&target, |query, source| {
            queries.push((query.to_string(), source.to_string()));
            if source == "YouTube" {
                vec![candidate(
                    "Midnight City (Sped Up)",
                    "Sped Up Nation",
                    243,
                    "Sped Up Nation",
                )]
            } else {
                let mut found = candidate(
                    "M83 - Midnight City (Official Audio)",
                    "M83",
                    243,
                    "M83 - Topic",
                );
                found.track.source = "SoundCloud".into();
                vec![found]
            }
        });

        let matched = matched.expect("SoundCloud stage should find a match");
        assert_eq!(matched.source, "SoundCloud");
        assert_eq!(queries.len(), 2);
        assert!(queries[0].0.starts_with("ytsearch4:"));
        assert!(queries[1].0.starts_with("scsearch4:"));

        let none = match_spotify_track_with(&target, |_, _| Vec::new());
        assert!(none.is_none());
        assert_eq!(failure_label(&target), "M83 — Midnight City");
    }

    #[test]
    fn unique_playlist_names_append_numeric_suffixes() {
        assert_eq!(unique_playlist_name("Mix", &[]), "Mix");
        assert_eq!(unique_playlist_name("Mix", &["Mix".to_string()]), "Mix (2)");
        assert_eq!(
            unique_playlist_name("Mix", &["Mix".to_string(), "Mix (2)".to_string()]),
            "Mix (3)"
        );
    }

    #[test]
    fn parses_next_data_from_raw_bytes_with_invalid_utf8_outside_script() {
        let mut html = b"<html>\xff\xfe<script id=\"__NEXT_DATA__\" type=\"application/json\">".to_vec();
        html.extend_from_slice(br#"{"props":{"pageProps":{"state":{"data":{"entity":{"name":"Raw Mix","trackList":[{"title":"One","subtitle":"Artist","duration":120000}],"totalCount":1}}}}}}"#);
        html.extend_from_slice(b"</script>\xff</html>");
        let parsed = parse_spotify_embed_bytes_for_kind(&html, SpotifyResourceKind::Playlist).unwrap();
        assert_eq!(parsed.name, "Raw Mix");
        assert_eq!(parsed.tracks.len(), 1);
    }

    #[test]
    fn normalizes_nbsp_in_spotify_subtitle_artists() {
        let mut html = b"<html><script id=\"__NEXT_DATA__\" type=\"application/json\">".to_vec();
        html.extend_from_slice("{\"props\":{\"pageProps\":{\"state\":{\"data\":{\"entity\":{\"name\":\"Today's Top Hits\",\"trackList\":[{\"title\":\"Song\",\"subtitle\":\"KAROL G,\u{00a0}Judeline,\u{00a0}rusowsky\",\"duration\":180000}]}}}}}}".as_bytes());
        html.extend_from_slice(b"</script></html>");
        let parsed = parse_spotify_embed_bytes_for_kind(&html, SpotifyResourceKind::Playlist).unwrap();
        assert_eq!(parsed.tracks[0].artist, "KAROL G, Judeline, rusowsky");
    }
}
