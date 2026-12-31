//! Share codes and clipboard helpers for playlists.
//!
//! Share codes use a self-contained, URL-safe Base64 payload (no third-party
//! crates) wrapped in a compact JSON array:
//!
//! `GP1:<urlsafe_base64>([name, [[id, title, artist, url, art_url, duration, source], ...]])`
//!
//! Local tracks never expose their filesystem paths. They are serialized as
//! `["", display_name, "", "", "", duration, "local", byte_size, fingerprint]`
//! and resolved against the recipient's own local index on import.

use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::local::{compute_file_fingerprint, LocalIndex};
use crate::types::{Playlist, Track};

const SHARE_PREFIX: &str = "GP1:";
const MAX_SHARE_CODE_LEN: usize = 256 * 1024;
const MAX_DECODED_BYTES: usize = 512 * 1024;
const MAX_JSON_CANDIDATES: usize = 64;
const MAX_JSON_ATTEMPTS: usize = 64;
const MAX_IMPORT_URLS: usize = 500;
const MAX_IMPORT_INPUT_BYTES: usize = 256 * 1024;
const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

#[derive(Debug, Clone)]
pub enum SharedEntry {
    Remote(Track),
    Local {
        name: String,
        byte_size: u64,
        fingerprint: String,
    },
}

#[derive(Debug, Clone)]
pub struct DecodedPlaylist {
    pub name: String,
    pub entries: Vec<SharedEntry>,
}

#[derive(Debug, Clone)]
pub struct ResolvedImport {
    pub playlist: Playlist,
    pub skipped_notices: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum ExtractedPlaylist {
    ShareCode(DecodedPlaylist),
    Url(String),
    UrlList(Vec<String>),
    /// A playlist/album URI or short URL to resolve on the Spotify worker thread.
    SpotifyUrl(String),
    YouTubePlaylist(String),
    SoundCloudSet(String),
    Tracks(Vec<Track>),
}

/// Encodes a playlist as a compact, copy-pasteable `GP1:` share code.
pub fn encode_playlist(playlist: &Playlist) -> String {
    let tracks: Vec<Value> = playlist
        .tracks
        .iter()
        .map(|track| {
            if track.source.eq_ignore_ascii_case("local") {
                let (byte_size, fingerprint) =
                    compute_file_fingerprint(Path::new(&track.url)).unwrap_or((0, String::new()));

                json!([
                    "",
                    track.title,
                    "",
                    "",
                    "",
                    track.duration,
                    "local",
                    byte_size,
                    fingerprint,
                ])
            } else {
                let source = if track.source.eq_ignore_ascii_case("soundcloud") {
                    "soundcloud"
                } else {
                    "ytmusic"
                };
                json!([
                    track.id,
                    track.title,
                    track.artist,
                    track.url,
                    track.art_url,
                    track.duration,
                    source,
                ])
            }
        })
        .collect();
    let value = json!([playlist.name, tracks]);
    let text = serde_json::to_string(&value).expect("playlist JSON cannot fail");

    format!("{SHARE_PREFIX}{}", base64_encode(text.as_bytes()))
}

/// Decodes a `GP1:` share code into playlist metadata and shared entries.
pub fn decode_share_code(code: &str) -> Result<DecodedPlaylist, String> {
    let code = code.trim();
    if code.len() > MAX_SHARE_CODE_LEN {
        return Err(format!(
            "share code exceeds the maximum length of {MAX_SHARE_CODE_LEN} bytes"
        ));
    }

    let payload = code
        .strip_prefix(SHARE_PREFIX)
        .or_else(|| code.strip_prefix("gp1:"))
        .ok_or_else(|| "share code must start with GP1:".to_string())?;

    let estimated_bytes = payload.len().saturating_mul(3).div_ceil(4);
    if estimated_bytes > MAX_DECODED_BYTES {
        return Err(format!(
            "share payload exceeds the maximum decoded size of {MAX_DECODED_BYTES} bytes"
        ));
    }

    let bytes = base64_decode(payload)?;
    if bytes.len() > MAX_DECODED_BYTES {
        return Err(format!(
            "share payload exceeds the maximum decoded size of {MAX_DECODED_BYTES} bytes"
        ));
    }

    let value: Value =
        serde_json::from_slice(&bytes).map_err(|err| format!("invalid share payload: {err}"))?;

    decoded_from_compact(value)
}

/// Exports online playlist track URLs as a plain newline-separated list.
/// Local tracks are omitted so filesystem paths are never leaked.
pub fn encode_playlist_links(playlist: &Playlist) -> String {
    playlist
        .tracks
        .iter()
        .filter(|t| !t.source.eq_ignore_ascii_case("local") && is_http_url(&t.url))
        .map(|t| t.url.trim())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parses a plain newline-separated list of URLs (ignoring blank lines and `#` comments).
/// Returns `Ok(Some(urls))` when there are at least 2 distinct URLs and no non-URL lines,
/// or `Err` when the input exceeds size/line safety caps.
pub fn extract_url_list_checked(raw: &str) -> Result<Option<Vec<String>>, String> {
    if raw.len() > MAX_IMPORT_INPUT_BYTES {
        return Err("Import text is too large (max 256 KB)".into());
    }
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let mut non_comment_count = 0;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        non_comment_count += 1;
        if non_comment_count > MAX_IMPORT_URLS {
            return Err(format!("Too many links (max {MAX_IMPORT_URLS})"));
        }
        if !is_http_url(trimmed) || trimmed.chars().any(char::is_whitespace) {
            return Ok(None);
        }
        let cleaned = trimmed.trim_end_matches([')', ',', '.', ';', ']', '}', '>', '"', '\'']);
        if cleaned.len() <= "https://".len() {
            return Ok(None);
        }
        if seen.insert(cleaned) {
            urls.push(cleaned.to_string());
        }
    }
    Ok((urls.len() >= 2).then_some(urls))
}

/// Extracts a share code, URL list, URL, or embedded playlist JSON from arbitrary text.
pub fn extract_from_text(raw: &str) -> Result<ExtractedPlaylist, String> {
    if let Some(playlist) = find_share_code(raw) {
        return Ok(ExtractedPlaylist::ShareCode(playlist));
    }
    if let Some(urls) = extract_url_list_checked(raw)? {
        return Ok(ExtractedPlaylist::UrlList(urls));
    }
    if let Some(resource) = crate::spotify_port::extract_spotify_resource(raw) {
        return Ok(ExtractedPlaylist::SpotifyUrl(match resource.kind {
            crate::spotify_port::SpotifyResourceKind::Playlist => {
                format!("spotify:playlist:{}", resource.id)
            }
            crate::spotify_port::SpotifyResourceKind::Album => {
                format!("spotify:album:{}", resource.id)
            }
        }));
    }
    if let Some(url) = crate::spotify_port::extract_spotify_short_url(raw) {
        return Ok(ExtractedPlaylist::SpotifyUrl(url));
    }
    if crate::spotify_port::contains_spotify_link(raw) {
        return Err(crate::spotify_port::UNSUPPORTED_SPOTIFY_MSG.into());
    }

    let json_values = json_candidates(raw);
    if let Some(url) = find_url(raw, &json_values) {
        if let Some(id) = youtube_playlist_id(&url) {
            return Ok(ExtractedPlaylist::YouTubePlaylist(id));
        }
        if is_soundcloud_set_url(&url) {
            return Ok(ExtractedPlaylist::SoundCloudSet(url));
        }
        return Ok(ExtractedPlaylist::Url(url));
    }
    if let Some(extracted) = find_json(json_values) {
        return Ok(extracted);
    }
    Err("no share code, URL, or playlist JSON found".into())
}

pub fn import_url_parts(url: &str) -> Option<(&str, &str)> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.contains('@') {
        return None;
    }
    let host = if let Some((host, port)) = authority.rsplit_once(':') {
        port.parse::<u16>().ok()?;
        host
    } else {
        authority
    };
    Some((host, &rest[end..]))
}

pub fn youtube_playlist_id(url: &str) -> Option<String> {
    let (host, path) = import_url_parts(url)?;
    let host = host.to_ascii_lowercase();
    let host = host
        .strip_prefix("www.")
        .or_else(|| host.strip_prefix("m."))
        .unwrap_or(&host);
    let route = path.split(['?', '#']).next()?;
    if !((matches!(host, "youtube.com" | "music.youtube.com")
        && matches!(route, "/playlist" | "/watch"))
        || host == "youtu.be")
    {
        return None;
    }
    let query = path.split('#').next()?.split_once('?')?.1;
    query.split('&').find_map(|part| {
        let (key, id) = part.split_once('=')?;
        let id = decode_query_component(id)?;
        (key == "list"
            && !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
        .then_some(id)
    })
}

fn decode_query_component(value: &str) -> Option<String> {
    let mut bytes = value.bytes();
    let mut decoded = Vec::with_capacity(value.len());
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'%' => {
                let high = (bytes.next()? as char).to_digit(16)?;
                let low = (bytes.next()? as char).to_digit(16)?;
                (high * 16 + low) as u8
            }
            b'+' => b' ',
            other => other,
        });
    }
    String::from_utf8(decoded).ok()
}

pub fn is_soundcloud_set_url(url: &str) -> bool {
    let Some((host, path)) = import_url_parts(url) else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    let parts: Vec<_> = path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_matches('/')
        .split('/')
        .collect();
    if host == "on.soundcloud.com" {
        return parts.len() == 1 && !parts[0].is_empty();
    }
    matches!(
        host.as_str(),
        "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com"
    ) && parts.len() == 3
        && !parts[0].is_empty()
        && parts[1] == "sets"
        && !parts[2].is_empty()
}

/// Resolves decoded entries against the recipient's local library.
pub fn resolve_decoded_playlist(
    decoded: DecodedPlaylist,
    local_index: &mut LocalIndex,
) -> ResolvedImport {
    let mut playlist = Playlist {
        id: fresh_id(),
        name: decoded.name,
        tracks: Vec::with_capacity(decoded.entries.len()),
    };
    let mut skipped_notices = Vec::new();

    for entry in decoded.entries {
        match entry {
            SharedEntry::Remote(mut track) => {
                let Some(source) = normalize_source(&track.source) else {
                    continue;
                };
                if source == "Local" || !is_http_url(&track.url) {
                    continue;
                }
                track.source = source.to_string();
                playlist.tracks.push(track);
            }
            SharedEntry::Local {
                name,
                byte_size,
                fingerprint,
            } => match local_index.resolve_match(byte_size, &fingerprint) {
                Some(track) => playlist.tracks.push(track),
                None => skipped_notices.push(format!(
                    "Did not transfer song: ({})---- because it was local",
                    sanitize_notice_name(&name)
                )),
            },
        }
    }

    ResolvedImport {
        playlist,
        skipped_notices,
    }
}

/// Pipes UTF-8 text into the platform clipboard command via stdin.
#[allow(dead_code)]
pub fn copy_to_clipboard(text: &str) -> bool {
    #[cfg(unix)]
    let mut command = Command::new("wl-copy");
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("clip");
        crate::types::hide_window(&mut command);
        command
    };
    let Ok(mut child) = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };

    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(text.as_bytes()).is_err() {
            let _ = child.wait();
            return false;
        }
    }

    child.wait().map(|status| status.success()).unwrap_or(false)
}

fn find_share_code(raw: &str) -> Option<DecodedPlaylist> {
    let bytes = raw.as_bytes();
    let mut search_from = 0;

    while let Some(offset) = raw[search_from..].find(SHARE_PREFIX) {
        let start = search_from + offset;
        let payload_start = start + SHARE_PREFIX.len();
        let mut end = payload_start;

        while end < bytes.len() {
            let ch = bytes[end];
            if ch.is_ascii_alphanumeric() || ch == b'-' || ch == b'_' || ch == b'=' {
                end += 1;
            } else {
                break;
            }
        }

        if end > payload_start {
            if let Ok(playlist) = decode_share_code(&raw[start..end]) {
                return Some(playlist);
            }
        }
        search_from = payload_start;
    }

    None
}

fn find_url(raw: &str, json_spans: &[(usize, usize, Value)]) -> Option<String> {
    let mut starts = Vec::new();
    for scheme in ["https://", "http://"] {
        starts.extend(raw.match_indices(scheme).map(|(index, _)| index));
    }
    starts.sort_unstable();

    for start in starts {
        if json_spans
            .iter()
            .any(|(begin, end, _)| start >= *begin && start < *end)
        {
            continue;
        }

        let end = raw[start..]
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\''))
            .map(|offset| start + offset)
            .unwrap_or(raw.len());

        let url = raw[start..end].trim_end_matches(|ch: char| {
            matches!(ch, ')' | ',' | '.' | ';' | ']' | '}' | '>' | '"' | '\'')
        });

        if !url.is_empty() {
            return Some(url.to_string());
        }
    }

    None
}

fn json_candidates(raw: &str) -> Vec<(usize, usize, Value)> {
    let mut candidates = Vec::new();
    let mut skip_until = 0usize;
    let mut attempts = 0usize;

    for (index, ch) in raw.char_indices() {
        if index < skip_until || (ch != '{' && ch != '[') {
            continue;
        }
        if attempts >= MAX_JSON_ATTEMPTS || candidates.len() >= MAX_JSON_CANDIDATES {
            break;
        }
        attempts += 1;

        let slice = &raw[index..];
        let mut stream = serde_json::Deserializer::from_str(slice).into_iter::<Value>();
        if let Some(Ok(value)) = stream.next() {
            let offset = stream.byte_offset();
            let end = index + offset;
            skip_until = end;
            candidates.push((
                index,
                end,
                if offset <= MAX_DECODED_BYTES {
                    value
                } else {
                    Value::Null
                },
            ));
        }
    }

    candidates
}

fn find_json_value(value: Value, depth: usize, budget: &mut usize) -> Option<ExtractedPlaylist> {
    if depth > 8 || *budget == 0 {
        return None;
    }
    *budget -= 1;

    if value.get("tracks").is_some() {
        if let Ok(playlist) = serde_json::from_value::<Playlist>(value.clone()) {
            if let Ok(decoded) = decoded_from_playlist(playlist) {
                return Some(ExtractedPlaylist::ShareCode(decoded));
            }
        }
    } else if value.is_array() {
        if let Ok(tracks) = serde_json::from_value::<Vec<Track>>(value.clone()) {
            if let Ok(tracks) = sanitize_tracks(tracks) {
                return Some(ExtractedPlaylist::Tracks(tracks));
            }
        }
    }

    match value {
        Value::Object(map) => map
            .into_values()
            .find_map(|child| find_json_value(child, depth + 1, budget)),
        Value::Array(items) => items
            .into_iter()
            .find_map(|child| find_json_value(child, depth + 1, budget)),
        _ => None,
    }
}

fn find_json(candidates: Vec<(usize, usize, Value)>) -> Option<ExtractedPlaylist> {
    for (_, _, value) in candidates {
        let mut budget = 256;
        if let Some(found) = find_json_value(value, 0, &mut budget) {
            return Some(found);
        }
    }
    None
}

fn decoded_from_compact(value: Value) -> Result<DecodedPlaylist, String> {
    let parts = value
        .as_array()
        .ok_or_else(|| "share payload must be an array".to_string())?;
    if parts.len() < 2 {
        return Err("share payload is missing name or tracks".into());
    }

    let name = parts[0].as_str().unwrap_or_default().to_string();
    let raw_tracks = parts[1]
        .as_array()
        .ok_or_else(|| "share payload tracks must be an array".to_string())?;

    let mut entries = Vec::with_capacity(raw_tracks.len());
    for raw_track in raw_tracks {
        let fields = raw_track
            .as_array()
            .ok_or_else(|| "each shared track must be an array".to_string())?;
        if fields.len() < 7 {
            return Err("each shared track needs at least 7 fields".into());
        }

        let text = |index: usize| {
            fields
                .get(index)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };

        let raw_source = text(6);
        let source = normalize_source(&raw_source)
            .ok_or_else(|| format!("unsupported track source: {raw_source}"))?;

        if source == "Local" {
            entries.push(SharedEntry::Local {
                name: text(1),
                byte_size: fields.get(7).and_then(Value::as_u64).unwrap_or(0),
                fingerprint: text(8),
            });
        } else {
            let url = text(3);
            if !is_http_url(&url) {
                return Err(format!(
                    "remote track URL must start with http:// or https://: {url}"
                ));
            }
            entries.push(SharedEntry::Remote(Track {
                id: text(0),
                title: text(1),
                artist: text(2),
                url,
                art_url: text(4),
                duration: fields.get(5).and_then(Value::as_i64).unwrap_or(0) as i32,
                source: source.to_string(),
                ..Track::default()
            }));
        }
    }

    Ok(DecodedPlaylist { name, entries })
}

fn decoded_from_playlist(playlist: Playlist) -> Result<DecodedPlaylist, String> {
    let mut entries = Vec::with_capacity(playlist.tracks.len());

    for track in playlist.tracks {
        let source = normalize_source(&track.source)
            .ok_or_else(|| format!("unsupported track source: {}", track.source))?;

        if source == "Local" {
            entries.push(SharedEntry::Local {
                name: track.title,
                byte_size: 0,
                fingerprint: String::new(),
            });
        } else {
            if !is_http_url(&track.url) {
                return Err(format!(
                    "remote track URL must start with http:// or https://: {}",
                    track.url
                ));
            }
            entries.push(SharedEntry::Remote(Track {
                source: source.to_string(),
                ..track
            }));
        }
    }

    Ok(DecodedPlaylist {
        name: playlist.name,
        entries,
    })
}

fn sanitize_tracks(tracks: Vec<Track>) -> Result<Vec<Track>, String> {
    let mut sanitized = Vec::with_capacity(tracks.len());

    for mut track in tracks {
        let source = normalize_source(&track.source)
            .ok_or_else(|| format!("unsupported track source: {}", track.source))?;
        if source == "Local" {
            continue;
        }
        if !is_http_url(&track.url) {
            return Err(format!(
                "remote track URL must start with http:// or https://: {}",
                track.url
            ));
        }
        track.source = source.to_string();
        sanitized.push(track);
    }

    Ok(sanitized)
}

fn normalize_source(source: &str) -> Option<&'static str> {
    if source.eq_ignore_ascii_case("local") {
        Some("Local")
    } else if source.eq_ignore_ascii_case("soundcloud") {
        Some("SoundCloud")
    } else if source.eq_ignore_ascii_case("ytmusic") || source.eq_ignore_ascii_case("youtube") {
        Some("YouTube")
    } else {
        None
    }
}

fn is_http_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn sanitize_notice_name(name: &str) -> String {
    name.chars().filter(|ch| !ch.is_control()).collect()
}

fn fresh_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("shared-{nanos}-{count}")
}

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);

    for chunk in data.chunks(3) {
        let first = chunk[0] as u32;
        let second = chunk.get(1).copied().unwrap_or(0) as u32;
        let third = chunk.get(2).copied().unwrap_or(0) as u32;
        let bits = (first << 16) | (second << 8) | third;

        out.push(BASE64_ALPHABET[((bits >> 18) & 0x3F) as usize] as char);
        out.push(BASE64_ALPHABET[((bits >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_ALPHABET[((bits >> 6) & 0x3F) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(BASE64_ALPHABET[(bits & 0x3F) as usize] as char);
        }
    }

    out
}

fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;

    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            b'=' => continue,
            _ if byte.is_ascii_whitespace() => continue,
            _ => return Err(format!("invalid base64 character: {}", byte as char)),
        } as u32;

        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xFF) as u8);
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn playlist_url_detection_preserves_single_tracks_and_lists() {
        assert_eq!(
            youtube_playlist_id("https://youtube.com:443/playlist?list=PL%5Fabc%2D123"),
            Some("PL_abc-123".into())
        );
        assert_eq!(
            youtube_playlist_id("https://youtube.com:443/watch?v=abc&list=PL%ZZ"),
            None
        );
        assert!(is_soundcloud_set_url("https://on.soundcloud.com:443/token"));
        for url in [
            "https://youtube.com/playlist?list=PL_abc-123",
            "https://music.youtube.com/playlist?list=PL_abc-123",
            "https://youtu.be/abcdefghijk?list=PL_abc-123",
            "https://youtube.com/watch?v=abcdefghijk&list=PL_abc-123",
            "https://www.youtube.com/playlist?list=PL_abc-123&index=2",
            "https://m.youtube.com/watch?list=PL_abc-123&v=abcdefghijk#fragment",
        ] {
            assert!(
                matches!(extract_from_text(url).unwrap(), ExtractedPlaylist::YouTubePlaylist(id) if id == "PL_abc-123"),
                "{url}"
            );
        }
        for url in [
            "https://soundcloud.com/artist/sets/mix",
            "https://m.soundcloud.com/artist/sets/mix",
            "https://www.soundcloud.com/artist/sets/mix?si=123",
            "https://on.soundcloud.com/token",
        ] {
            assert!(
                matches!(extract_from_text(url).unwrap(), ExtractedPlaylist::SoundCloudSet(found) if found == url)
            );
        }
        for url in [
            "https://youtube.com/watch?v=abcdefghijk",
            "https://soundcloud.com/artist/song",
            "https://youtube.com/playlist?list=bad%20id",
            "https://youtube.com/playlist?list=",
            "https://youtube.com.evil.test/playlist?list=PLabc",
            "https://soundcloud.com.evil.test/user/sets/mix",
        ] {
            assert!(
                matches!(extract_from_text(url).unwrap(), ExtractedPlaylist::Url(found) if found == url)
            );
        }
        assert!(
            matches!(extract_from_text("https://youtube.com/playlist?list=PLabc\nhttps://soundcloud.com/user/sets/mix").unwrap(), ExtractedPlaylist::UrlList(urls) if urls.len() == 2)
        );
        for url in [
            "https://open.spotify.com/playlist/1234567890123456789012",
            "https://open.spotify.com/album/1234567890123456789012",
            "https://spotify.link/abc",
        ] {
            assert!(matches!(
                extract_from_text(url).unwrap(),
                ExtractedPlaylist::SpotifyUrl(_)
            ));
        }
        let code = encode_playlist(&Playlist {
            id: String::new(),
            name: "Shared".into(),
            tracks: vec![],
        });
        assert!(matches!(
            extract_from_text(&format!("{code}\nhttps://youtube.com/playlist?list=PLabc")).unwrap(),
            ExtractedPlaylist::ShareCode(_)
        ));
    }

    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn sample_playlist() -> Playlist {
        Playlist {
            id: "original-id".into(),
            name: "Road Trip".into(),
            tracks: vec![
                Track {
                    id: "track-1".into(),
                    title: "First Song".into(),
                    artist: "Artist One".into(),
                    url: "https://youtu.be/first".into(),
                    art_url: "https://img.example/first.jpg".into(),
                    duration: 215,
                    source: "YouTube".into(),
                    ..Track::default()
                },
                Track {
                    id: "track-2".into(),
                    title: "Second Song".into(),
                    artist: "Artist Two".into(),
                    url: "https://soundcloud.com/artist/second".into(),
                    art_url: String::new(),
                    duration: 0,
                    source: "SoundCloud".into(),
                    ..Track::default()
                },
            ],
        }
    }

    fn temp_path(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "flyplayer-share-{label}-{}-{nanos}",
            std::process::id()
        ))
    }

    fn compact_code(value: Value) -> String {
        let text = serde_json::to_string(&value).unwrap();
        format!("{SHARE_PREFIX}{}", base64_encode(text.as_bytes()))
    }

    #[test]
    fn share_code_roundtrip() {
        let playlist = sample_playlist();
        let code = encode_playlist(&playlist);

        assert!(code.starts_with("GP1:"));
        assert!(!code.contains('='));

        let decoded = decode_share_code(&code).unwrap();
        assert_eq!(decoded.name, "Road Trip");
        assert_eq!(decoded.entries.len(), 2);

        match &decoded.entries[0] {
            SharedEntry::Remote(track) => {
                assert_eq!(track.id, "track-1");
                assert_eq!(track.title, "First Song");
                assert_eq!(track.artist, "Artist One");
                assert_eq!(track.url, "https://youtu.be/first");
                assert_eq!(track.art_url, "https://img.example/first.jpg");
                assert_eq!(track.duration, 215);
                assert_eq!(track.source, "YouTube");
            }
            other => panic!("expected remote track, got {other:?}"),
        }

        let resolved = resolve_decoded_playlist(decoded, &mut LocalIndex::from_tracks(&[]));
        assert_eq!(resolved.playlist.tracks.len(), 2);
        assert!(resolved.playlist.id.starts_with("shared-"));
        assert_ne!(resolved.playlist.id, playlist.id);
        assert!(resolved.skipped_notices.is_empty());
    }

    #[test]
    fn extracts_share_code_from_chat_text() {
        let playlist = sample_playlist();
        let code = encode_playlist(&playlist);
        let text = format!("hey listen to {code}!!");

        match extract_from_text(&text).unwrap() {
            ExtractedPlaylist::ShareCode(found) => {
                assert_eq!(found.name, "Road Trip");
                assert_eq!(found.entries.len(), 2);
            }
            other => panic!("expected share code, got {other:?}"),
        }
    }

    #[test]
    fn extracts_url_from_text() {
        let text = "check https://www.youtube.com/watch?v=abc&list=PL123, thanks!";
        match extract_from_text(text).unwrap() {
            ExtractedPlaylist::YouTubePlaylist(id) => {
                assert_eq!(id, "PL123");
            }
            other => panic!("expected YouTube playlist, got {other:?}"),
        }

        let text = "listen: https://soundcloud.com/artist/sets/mix).";
        match extract_from_text(text).unwrap() {
            ExtractedPlaylist::SoundCloudSet(url) => {
                assert_eq!(url, "https://soundcloud.com/artist/sets/mix");
            }
            other => panic!("expected SoundCloud set, got {other:?}"),
        }
    }

    #[test]
    fn extracts_spotify_playlist_from_text() {
        let id = "37i9dQZF1DXcBWIGoYBM5M";
        let cases = [
            format!("https://open.spotify.com/playlist/{id}"),
            format!("https://open.spotify.com/playlist/{id}?si=abc123"),
            format!("https://open.spotify.com/intl-en/playlist/{id}?si=abc#frag"),
            format!("https://open.spotify.com/user/alice/playlist/{id}/?si=abc"),
            format!("https://open.spotify.com/user/playlist/playlist/{id}"),
            format!("spotify:playlist:{id}"),
            format!("spotify%3Aplaylist%3A{id}"),
            format!("listen to this {id} ... https://open.spotify.com/playlist/{id}/ thanks"),
            format!(
                "https://example.com/first then [my mix](https://open.spotify.com/playlist/{id})."
            ),
        ];

        for text in cases {
            match extract_from_text(&text).unwrap() {
                ExtractedPlaylist::SpotifyUrl(found) => {
                    assert_eq!(found, format!("spotify:playlist:{id}"))
                }
                other => panic!("expected Spotify playlist, got {other:?}"),
            }
        }
    }

    #[test]
    fn extracts_spotify_albums_before_generic_urls() {
        let id = "6s84u2TUpR3wdUv4NgKA2j";
        for text in [
            format!("https://open.spotify.com/album/{id}"),
            format!("https://open.spotify.com/album/{id}?si=abc123"),
            format!("https://open.spotify.com/album/{id}/"),
            format!("https://open.spotify.com/intl-en/album/{id}/?si=abc#frag"),
            format!("https://open.spotify.com/embed/album/{id}"),
            format!("https://open.spotify.com/intl-en/embed/album/{id}/?si=abc"),
            format!("open.spotify.com/album/{id}"),
            format!("HTTPS://OPEN.SPOTIFY.COM/album/{id}"),
            format!("spotify:album:{id}"),
            format!("spotify%3Aalbum%3A{id}"),
            format!("spotify%3aalbum%3a{id}"),
            format!("listen to https://open.spotify.com/album/{id}/ thanks"),
            format!("https://example.com/first then [album](https://open.spotify.com/album/{id})."),
        ] {
            let extracted = extract_from_text(&text).unwrap();
            assert!(!matches!(extracted, ExtractedPlaylist::Url(_)), "{text}");
            match extracted {
                ExtractedPlaylist::SpotifyUrl(found) => {
                    assert_eq!(found, format!("spotify:album:{id}"));
                }
                other => panic!("expected Spotify album for {text:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn routes_spotify_short_links_before_generic_urls() {
        for host in ["spotify.link", "spoti.fi"] {
            for text in [
                format!("https://{host}/AbC123?si=test"),
                format!("listen: <https://{host}/AbC123?si=test> thanks"),
                format!("https://example.com/first then (https://{host}/AbC123?si=test)."),
                format!("{host}/AbC123?si=test"),
            ] {
                match extract_from_text(&text).unwrap() {
                    ExtractedPlaylist::SpotifyUrl(url) => {
                        assert_eq!(url, format!("https://{host}/AbC123?si=test"));
                    }
                    other => panic!("expected Spotify short link for {text:?}, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn spotify_links_never_fall_through_to_generic_urls() {
        for host in [
            "spotify.com",
            "open.spotify.com",
            "spotify.link",
            "spoti.fi",
        ] {
            for path in ["", "/", "/track/abc", "/album/abc", "/playlist/invalid"] {
                let text = format!("listen to https://{host}{path}");
                let result = extract_from_text(&text);
                assert!(
                    !matches!(result, Ok(ExtractedPlaylist::Url(_))),
                    "Spotify reached generic URL routing: {text}"
                );
                if host.ends_with("spotify.com") || path.trim_matches('/').is_empty() {
                    assert_eq!(
                        result.unwrap_err(),
                        crate::spotify_port::UNSUPPORTED_SPOTIFY_MSG
                    );
                }
            }
        }
        for text in [
            "https://OPEN.SPOTIFY.COM/track/abc",
            "spotify:track:abc",
            "spotify:album:abc",
            "https://example.com/first then https://open.spotify.com/album/abc",
        ] {
            assert_eq!(
                extract_from_text(text).unwrap_err(),
                crate::spotify_port::UNSUPPORTED_SPOTIFY_MSG,
                "{text}"
            );
        }
    }

    #[test]
    fn extracts_json_fallback() {
        let playlist = sample_playlist();

        let object_json = serde_json::to_string(&playlist).unwrap();
        let text = format!("here is my playlist: {object_json}");
        match extract_from_text(&text).unwrap() {
            ExtractedPlaylist::ShareCode(found) => {
                assert_eq!(found.name, "Road Trip");
                assert_eq!(found.entries.len(), 2);
            }
            other => panic!("expected playlist object, got {other:?}"),
        }

        let tracks_json = serde_json::to_string(&playlist.tracks).unwrap();
        let text = format!("tracks: {tracks_json} end");
        match extract_from_text(&text).unwrap() {
            ExtractedPlaylist::Tracks(found) => {
                assert_eq!(found.len(), 2);
                assert_eq!(found[1].title, "Second Song");
            }
            other => panic!("expected track list, got {other:?}"),
        }
    }

    #[test]
    fn gp1_export_hides_local_filesystem_paths() {
        let path = temp_path("hidden-path.mp3");
        fs::write(&path, b"not really audio, but enough for a fingerprint").unwrap();

        let playlist = Playlist {
            id: "local-list".into(),
            name: "Local Mix".into(),
            tracks: vec![Track {
                id: path.to_string_lossy().into_owned(),
                title: "Private Song".into(),
                artist: "Local".into(),
                url: path.to_string_lossy().into_owned(),
                art_url: String::new(),
                duration: 42,
                source: "Local".into(),
                ..Track::default()
            }],
        };

        let code = encode_playlist(&playlist);
        let payload = code.strip_prefix(SHARE_PREFIX).unwrap();
        let json_text = String::from_utf8(base64_decode(payload).unwrap()).unwrap();
        let path_text = path.to_string_lossy();

        assert!(!json_text.contains(path_text.as_ref()));
        assert!(!json_text.contains(path.file_name().unwrap().to_str().unwrap()));
        assert!(json_text.contains("\"local\""));

        let decoded = decode_share_code(&code).unwrap();
        match &decoded.entries[0] {
            SharedEntry::Local {
                name,
                byte_size,
                fingerprint,
            } => {
                assert_eq!(name, "Private Song");
                assert_eq!(*byte_size, 46);
                assert_eq!(fingerprint.len(), 16);
                assert!(!fingerprint.is_empty());
            }
            other => panic!("expected local entry, got {other:?}"),
        }

        let _ = fs::remove_file(path);
    }

    #[test]
    fn fingerprints_small_and_large_files_deterministically() {
        let small = temp_path("small.mp3");
        fs::write(&small, b"tiny audio payload").unwrap();
        let (small_size, small_hash) = compute_file_fingerprint(&small).unwrap();
        assert_eq!(small_size, 18);
        assert_eq!(small_hash.len(), 16);
        assert_eq!(
            small_hash,
            compute_file_fingerprint(&small).unwrap().1,
            "small-file fingerprint must be deterministic"
        );

        let large = temp_path("large.mp3");
        let large_bytes = vec![b'a'; 220 * 1024];
        fs::write(&large, &large_bytes).unwrap();
        let (large_size, large_hash) = compute_file_fingerprint(&large).unwrap();
        assert_eq!(large_size, 220 * 1024);
        assert_eq!(large_hash.len(), 16);
        assert_eq!(
            large_hash,
            compute_file_fingerprint(&large).unwrap().1,
            "large-file fingerprint must be deterministic"
        );

        let mut changed = large_bytes;
        changed[70 * 1024] = b'b';
        fs::write(&large, changed).unwrap();
        assert_eq!(
            large_hash,
            compute_file_fingerprint(&large).unwrap().1,
            "large files only hash the start/middle/end windows"
        );

        let _ = fs::remove_file(small);
        let _ = fs::remove_file(large);
    }

    #[test]
    fn local_index_matches_and_missing_entries_become_notices() {
        let matched_path = temp_path("matched.mp3");
        let missing_path = temp_path("missing.mp3");
        fs::write(&matched_path, b"matching local audio").unwrap();
        fs::write(&missing_path, b"different local audio").unwrap();

        let matched_track = Track {
            id: matched_path.to_string_lossy().into_owned(),
            title: "Matched".into(),
            artist: "Local".into(),
            url: matched_path.to_string_lossy().into_owned(),
            art_url: String::new(),
            duration: 1,
            source: "Local".into(),
            ..Track::default()
        };
        let (byte_size, fingerprint) = compute_file_fingerprint(&matched_path).unwrap();
        let (_missing_size, missing_fingerprint) = compute_file_fingerprint(&missing_path).unwrap();

        let mut index = LocalIndex::from_tracks(&[matched_track.clone()]);
        let decoded = DecodedPlaylist {
            name: "Incoming".into(),
            entries: vec![
                SharedEntry::Local {
                    name: "Matched".into(),
                    byte_size,
                    fingerprint,
                },
                SharedEntry::Local {
                    name: "Bad\nName\tHere".into(),
                    byte_size,
                    fingerprint: missing_fingerprint,
                },
            ],
        };

        let resolved = resolve_decoded_playlist(decoded, &mut index);
        assert_eq!(resolved.playlist.tracks.len(), 1);
        assert_eq!(resolved.playlist.tracks[0].url, matched_track.url);
        assert_eq!(
            resolved.skipped_notices,
            vec!["Did not transfer song: (BadNameHere)---- because it was local".to_string()]
        );

        let _ = fs::remove_file(matched_path);
        let _ = fs::remove_file(missing_path);
    }

    #[test]
    fn renamed_local_file_matches_via_fingerprint() {
        let source_dir = temp_path("fingerprint-source");
        let renamed_dir = temp_path("fingerprint-renamed");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&renamed_dir).unwrap();
        let original = source_dir.join("original.mp3");
        let renamed = renamed_dir.join("renamed.mp3");
        let bytes = b"exact same audio bytes for fingerprint matching";
        fs::write(&original, bytes).unwrap();
        fs::write(&renamed, bytes).unwrap();

        let playlist = Playlist {
            id: "local-rename".into(),
            name: "Renamed Mix".into(),
            tracks: vec![Track {
                id: original.to_string_lossy().into_owned(),
                title: "Renamed Song".into(),
                artist: "Local".into(),
                url: original.to_string_lossy().into_owned(),
                art_url: String::new(),
                duration: 10,
                source: "Local".into(),
                ..Track::default()
            }],
        };

        let code = encode_playlist(&playlist);
        let decoded = decode_share_code(&code).unwrap();
        let renamed_track = Track {
            id: renamed.to_string_lossy().into_owned(),
            title: "Renamed Song".into(),
            artist: "Local".into(),
            url: renamed.to_string_lossy().into_owned(),
            art_url: String::new(),
            duration: 10,
            source: "Local".into(),
            ..Track::default()
        };
        let mut index = LocalIndex::from_tracks(&[renamed_track]);
        let resolved = resolve_decoded_playlist(decoded, &mut index);

        assert!(resolved.skipped_notices.is_empty());
        assert_eq!(resolved.playlist.tracks.len(), 1);
        assert_eq!(
            resolved.playlist.tracks[0].url,
            renamed.to_string_lossy().as_ref()
        );
        assert_ne!(
            resolved.playlist.tracks[0].url,
            original.to_string_lossy().as_ref()
        );

        let _ = fs::remove_dir_all(source_dir);
        let _ = fs::remove_dir_all(renamed_dir);
    }

    #[test]
    fn missing_local_track_partial_import_preserves_valid_tracks() {
        let matched_path = temp_path("partial-matched.mp3");
        let missing_path = temp_path("partial-missing.mp3");
        fs::write(&matched_path, b"matched local audio bytes").unwrap();
        fs::write(&missing_path, b"missing local audio bytes").unwrap();

        let matched_track = Track {
            id: matched_path.to_string_lossy().into_owned(),
            title: "Matched".into(),
            artist: "Local".into(),
            url: matched_path.to_string_lossy().into_owned(),
            art_url: String::new(),
            duration: 3,
            source: "Local".into(),
            ..Track::default()
        };
        let (_missing_size, missing_fingerprint) = compute_file_fingerprint(&missing_path).unwrap();

        let playlist = Playlist {
            id: "partial".into(),
            name: "Partial Mix".into(),
            tracks: vec![
                Track {
                    id: "remote-1".into(),
                    title: "Remote Song".into(),
                    artist: "Remote Artist".into(),
                    url: "https://youtu.be/remote".into(),
                    art_url: String::new(),
                    duration: 120,
                    source: "YouTube".into(),
                    ..Track::default()
                },
                matched_track.clone(),
                Track {
                    id: missing_path.to_string_lossy().into_owned(),
                    title: "Missing".into(),
                    artist: "Local".into(),
                    url: missing_path.to_string_lossy().into_owned(),
                    art_url: String::new(),
                    duration: 4,
                    source: "Local".into(),
                    ..Track::default()
                },
            ],
        };

        let code = encode_playlist(&playlist);
        let mut decoded = decode_share_code(&code).unwrap();
        // Force the missing track's fingerprint to one no local file can match.
        if let Some(SharedEntry::Local { fingerprint, .. }) = decoded.entries.last_mut() {
            *fingerprint = missing_fingerprint;
        }
        let mut index = LocalIndex::from_tracks(&[matched_track]);
        let resolved = resolve_decoded_playlist(decoded, &mut index);

        assert_eq!(resolved.playlist.tracks.len(), 2);
        assert_eq!(resolved.playlist.tracks[0].title, "Remote Song");
        assert_eq!(resolved.playlist.tracks[1].url, playlist.tracks[1].url);
        assert_eq!(
            resolved.skipped_notices,
            vec!["Did not transfer song: (Missing)---- because it was local".to_string()]
        );

        let _ = fs::remove_file(matched_path);
        let _ = fs::remove_file(missing_path);
    }

    #[test]
    fn rejects_oversized_share_codes_before_decoding() {
        let oversized = format!("{SHARE_PREFIX}{}", "A".repeat(MAX_SHARE_CODE_LEN));
        let error = decode_share_code(&oversized).unwrap_err();
        assert!(error.contains("maximum length"));
    }

    #[test]
    fn source_allowlist_normalizes_and_rejects_unknowns() {
        let allowed = compact_code(json!([
            "Allowed",
            [
                ["", "Local Song", "", "", "", 12, "local", 0, ""],
                [
                    "id",
                    "YT Song",
                    "Artist",
                    "https://youtube.com/watch?v=1",
                    "",
                    30,
                    "ytmusic"
                ],
                [
                    "id2",
                    "SC Song",
                    "Artist",
                    "https://soundcloud.com/a/b",
                    "",
                    31,
                    "soundcloud"
                ],
                [
                    "id3",
                    "YT Alias",
                    "Artist",
                    "http://example.com/song",
                    "",
                    32,
                    "youtube"
                ],
            ]
        ]));
        let decoded = decode_share_code(&allowed).unwrap();
        assert_eq!(decoded.entries.len(), 4);
        assert!(matches!(
            decoded.entries[0],
            SharedEntry::Local { ref name, .. } if name == "Local Song"
        ));
        assert!(matches!(
            &decoded.entries[1],
            SharedEntry::Remote(track) if track.source == "YouTube"
        ));
        assert!(matches!(
            &decoded.entries[2],
            SharedEntry::Remote(track) if track.source == "SoundCloud"
        ));
        assert!(matches!(
            &decoded.entries[3],
            SharedEntry::Remote(track) if track.source == "YouTube"
        ));

        let unknown = compact_code(json!([
            "Bad",
            [[
                "id",
                "Song",
                "Artist",
                "https://example.com",
                "",
                0,
                "spotify"
            ]]
        ]));
        assert!(decode_share_code(&unknown).is_err());

        let non_http = compact_code(json!([
            "Bad URL",
            [[
                "id",
                "Song",
                "Artist",
                "file:///etc/passwd",
                "",
                0,
                "youtube"
            ]]
        ]));
        assert!(decode_share_code(&non_http).is_err());
    }

    #[test]
    fn json_candidates_skips_nested_spans_and_caps_attempts() {
        let repeated = "{\"a\":1}".repeat(200);
        let found = json_candidates(&repeated);
        assert_eq!(found.len(), MAX_JSON_CANDIDATES);

        let nested = "[".repeat(2000) + &"]".repeat(2000);
        assert!(json_candidates(&nested).is_empty());

        let mixed = format!("{} https://example.com/ok", "{\"k\":\"v\"}".repeat(100));
        match extract_from_text(&mixed).unwrap() {
            ExtractedPlaylist::Url(url) => assert_eq!(url, "https://example.com/ok"),
            other => panic!("expected URL, got {other:?}"),
        }

        let wrapped = serde_json::json!({
            "playlist": sample_playlist()
        })
        .to_string();
        match extract_from_text(&wrapped).unwrap() {
            ExtractedPlaylist::ShareCode(found) => assert_eq!(found.name, "Road Trip"),
            other => panic!("expected wrapped playlist, got {other:?}"),
        }
        let wrapped_array = serde_json::json!([sample_playlist()]).to_string();
        match extract_from_text(&wrapped_array).unwrap() {
            ExtractedPlaylist::ShareCode(found) => assert_eq!(found.name, "Road Trip"),
            other => panic!("expected wrapped array playlist, got {other:?}"),
        }
    }

    #[test]
    fn extracts_plain_url_list_ignoring_blanks_and_comments() {
        let raw = "\n# My mix\nhttps://www.youtube.com/watch?v=dQw4w9WgXcQ\n\n  https://soundcloud.com/artist/song  \n# Spotify link\nhttps://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC\n";
        match extract_from_text(raw).unwrap() {
            ExtractedPlaylist::UrlList(urls) => assert_eq!(
                urls,
                vec![
                    "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                    "https://soundcloud.com/artist/song",
                    "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC",
                ]
            ),
            other => panic!("expected UrlList, got {other:?}"),
        }

        // Single URL with comment still routes through single-URL / Spotify extraction.
        let single_spotify = "# favs\nhttps://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M\n";
        match extract_from_text(single_spotify).unwrap() {
            ExtractedPlaylist::SpotifyUrl(u) => {
                assert_eq!(u, "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M")
            }
            other => panic!("expected SpotifyUrl, got {other:?}"),
        }

        // Non-URL line disqualifies UrlList detection.
        let mixed_text =
            "check these out:\nhttps://youtu.be/dQw4w9WgXcQ\nhttps://youtu.be/9bZkp7q19f0\n";
        assert!(extract_url_list_checked(mixed_text).unwrap().is_none());
    }

    #[test]
    fn url_list_deduplicates_in_insertion_order_and_falls_back_to_single_url() {
        let first = "https://youtube.com/watch?v=first";
        let second = "https://soundcloud.com/artist/second";
        let raw = format!("{second}\n{first}\n{second}\n{first}");
        assert_eq!(
            extract_url_list_checked(&raw).unwrap().unwrap(),
            vec![second, first]
        );
        let duplicates = format!("{first}\n{first}");
        assert_eq!(extract_url_list_checked(&duplicates).unwrap(), None);
        match extract_from_text(&duplicates).unwrap() {
            ExtractedPlaylist::Url(url) => assert_eq!(url, first),
            other => panic!("expected single URL, got {other:?}"),
        }
    }

    #[test]
    fn url_list_trims_trailing_wrapper_punctuation_before_deduplication() {
        let first = "https://youtube.com/watch?v=first";
        let second = "https://soundcloud.com/artist/second";
        for suffix in [")", ",", ".", ";", "]", "}", ">", "\"", "'", "),.;]}>\"'"] {
            let raw = format!("{first}{suffix}\n{second}{suffix}\n{first}");
            assert_eq!(
                extract_url_list_checked(&raw).unwrap().unwrap(),
                vec![first, second],
                "suffix: {suffix:?}"
            );
        }
    }

    #[test]
    fn url_list_accepts_mixed_case_and_rejects_invalid_standalone_urls() {
        let mixed_case = "HTTPS://YouTube.com/watch?v=first";
        let second = "http://example.com/second";
        assert_eq!(
            extract_url_list_checked(&format!("{mixed_case}\n{second}"))
                .unwrap()
                .unwrap(),
            vec![mixed_case, second]
        );
        for invalid in [
            "//youtube.com/watch?v=first",
            "https://",
            "http://",
            "https://).",
            "https://youtube.com/watch?v=first extra",
            "https://youtube.com/watch?v=first\textra",
            "https://youtube.com/watch?v=first\u{2003}extra",
        ] {
            assert_eq!(
                extract_url_list_checked(&format!("{second}\n{invalid}")),
                Ok(None),
                "invalid: {invalid:?}"
            );
        }
    }

    #[test]
    fn url_list_line_cap_counts_duplicates_but_not_blanks_or_comments() {
        let at_limit = "# comment\n\nhttps://example.com/first\n".repeat(MAX_IMPORT_URLS);
        assert_eq!(extract_url_list_checked(&at_limit), Ok(None));
        for last in [
            "https://example.com/first",
            "https://example.com/second",
            "invalid",
        ] {
            let over_limit = format!("{at_limit}{last}");
            assert_eq!(
                extract_url_list_checked(&over_limit),
                Err(format!("Too many links (max {MAX_IMPORT_URLS})"))
            );
            assert_eq!(
                extract_from_text(&over_limit).unwrap_err(),
                format!("Too many links (max {MAX_IMPORT_URLS})")
            );
        }
    }

    #[test]
    fn caps_url_list_import_and_rejects_oversized_input() {
        let at_limit = (0..MAX_IMPORT_URLS)
            .map(|i| format!("https://youtu.be/id{i:09}"))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed = extract_url_list_checked(&at_limit).unwrap().unwrap();
        assert_eq!(parsed.len(), MAX_IMPORT_URLS);

        let over_limit = (0..=MAX_IMPORT_URLS)
            .map(|i| format!("https://youtu.be/id{i:09}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(extract_url_list_checked(&over_limit).is_err());

        let huge = "https://youtu.be/dQw4w9WgXcQ\n".repeat(MAX_IMPORT_INPUT_BYTES / 20);
        assert!(extract_url_list_checked(&huge).is_err());
    }

    #[test]
    fn encode_playlist_links_exports_online_urls_only() {
        let pl = Playlist {
            id: "p1".into(),
            name: "Mix".into(),
            tracks: vec![
                Track {
                    id: "yt1".into(),
                    title: "YT".into(),
                    url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
                    source: "YouTube".into(),
                    ..Default::default()
                },
                Track {
                    id: "loc1".into(),
                    title: "Local".into(),
                    url: "/home/user/secret/song.mp3".into(),
                    source: "Local".into(),
                    ..Default::default()
                },
                Track {
                    id: "sc1".into(),
                    title: "SC".into(),
                    url: "https://soundcloud.com/artist/track".into(),
                    source: "SoundCloud".into(),
                    ..Default::default()
                },
            ],
        };
        assert_eq!(
            encode_playlist_links(&pl),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ\nhttps://soundcloud.com/artist/track"
        );
    }
}
