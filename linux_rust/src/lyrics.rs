//! LRCLIB and lyrics.ovh lookup and dependency-free LRC parsing.

use crate::search::is_rtl_text;
use crate::types::trim_allocator;
use serde_json::Value;
use std::io::Read;
use std::time::Duration;

const LRCLIB_URL: &str = "https://lrclib.net/api";
const LYRICS_OVH_URL: &str = "https://api.lyrics.ovh/v1";
const USER_AGENT: &str = concat!("FlyPlayer/", env!("CARGO_PKG_VERSION"));
const MAX_RESPONSE_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct LyricLine {
    pub time_sec: f64,
    pub text: String,
    pub is_rtl: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LyricsResult {
    pub synced: bool,
    pub lines: Vec<LyricLine>,
}

/// Parses timed lines, preserving blank cues and the order of equal timestamps.
/// The last valid offset applies globally; adjusted times cannot precede zero.
pub fn parse_lrc(raw: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    let mut offset_ms = 0_i64;
    for raw_line in raw.trim_start_matches('\u{feff}').lines() {
        let mut rest = raw_line.trim();
        let mut timestamps = Vec::new();
        while let Some(tag_start) = rest.strip_prefix('[') {
            let Some((tag, after)) = tag_start.split_once(']') else {
                break;
            };
            if let Some(time) = parse_timestamp(tag) {
                timestamps.push(time);
            } else if let Some((key, value)) = tag.split_once(':') {
                if key.eq_ignore_ascii_case("offset") {
                    if let Ok(offset) = value.trim().parse::<i64>() {
                        offset_ms = offset;
                    }
                } else if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_alphabetic()) {
                    break;
                }
            } else {
                // A bracketed lyric such as [Chorus] is part of the text.
                break;
            }
            rest = after.trim_start();
        }
        let text = rest.trim();
        let is_rtl = is_rtl_text(text);
        for time_sec in timestamps {
            lines.push(LyricLine {
                time_sec,
                text: text.to_string(),
                is_rtl,
            });
        }
    }

    for line in &mut lines {
        line.time_sec = (line.time_sec + offset_ms as f64 / 1000.0).max(0.0);
    }
    lines.sort_by(|left, right| left.time_sec.total_cmp(&right.time_sec));
    lines
}

fn parse_timestamp(tag: &str) -> Option<f64> {
    let (minutes, seconds) = tag.split_once(':')?;
    if minutes.is_empty() || !minutes.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let (whole, fraction) = seconds
        .split_once('.')
        .map_or((seconds, None), |(whole, fraction)| (whole, Some(fraction)));
    if whole.len() != 2 || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if let Some(fraction) = fraction {
        if !(1..=3).contains(&fraction.len()) || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
    }
    let minutes = minutes.parse::<u64>().ok()?;
    let seconds = seconds.parse::<f64>().ok()?;
    (seconds < 60.0).then_some(minutes as f64 * 60.0 + seconds)
}

/// Returns nonempty, trimmed lines without timestamps.
pub fn parse_plain_lyrics(raw: &str) -> Vec<LyricLine> {
    raw.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| LyricLine {
            time_sec: -1.0,
            text: text.to_string(),
            is_rtl: is_rtl_text(text),
        })
        .collect()
}

/// Finds the last cue at or before playback in sorted, synced lines, in O(log n).
/// Plain lyrics and positions before the first cue have no active line.
pub fn active_line_index(lines: &[LyricLine], position_sec: f64) -> Option<usize> {
    if lines.first()?.time_sec < 0.0 {
        return None;
    }
    lines
        .partition_point(|line| line.time_sec <= position_sec)
        .checked_sub(1)
}

/// Infer the artist from `Artist - Title` for placeholders and uploader channels.
pub fn clean_track_metadata(title: &str, artist: &str) -> (String, String) {
    let title = clean_metadata_field(title, true);
    let channel = clean_metadata_field(artist, false);
    let artist = strip_channel_suffixes(&channel);
    let placeholder = matches!(
        artist.to_ascii_lowercase().as_str(),
        "" | "local" | "unknown artist" | "various artists" | "release"
    );
    let uploader = channel != artist
        || channel
            .to_ascii_lowercase()
            .split(|ch: char| !ch.is_alphanumeric())
            .any(|token| {
                [
                    "lyric", "lyrics", "vevo", "records", "music", "topic", "official", "channel",
                    "tv", "promo",
                ]
                .contains(&token)
            });
    if placeholder || (uploader && !title.to_lowercase().starts_with(&artist.to_lowercase())) {
        if let Some((prefix, suffix)) = split_track(&title) {
            return (
                suffix.to_string(),
                strip_channel_suffixes(prefix).to_string(),
            );
        }
    }
    let artist = if placeholder { "" } else { artist };
    (title, artist.to_string())
}

fn split_track(text: &str) -> Option<(&str, &str)> {
    [" - ", " – ", " — "]
        .iter()
        .filter_map(|sep| text.split_once(sep))
        .min_by_key(|(prefix, _)| prefix.len())
}

fn strip_channel_suffixes(mut artist: &str) -> &str {
    const SUFFIXES: [&str; 9] = [
        " - topic",
        " – topic",
        " — topic",
        " official channel",
        " official music",
        " music official",
        " music channel",
        " official",
        "vevo",
    ];
    let lower = artist.to_ascii_lowercase();
    loop {
        let Some(suffix) = SUFFIXES
            .into_iter()
            .find(|suffix| lower[..artist.len()].ends_with(*suffix))
        else {
            break;
        };
        let prefix = artist[..artist.len() - suffix.len()].trim_end();
        if prefix.is_empty() || (suffix == "vevo" && prefix.chars().nth(1).is_none()) {
            break;
        }
        artist = prefix;
    }
    artist
}

fn is_feature(tag: &str) -> bool {
    let mut words = tag.split_whitespace();
    let marker = words.next().unwrap_or_default();
    ["feat.", "ft.", "featuring"]
        .iter()
        .any(|name| marker.eq_ignore_ascii_case(name))
        && words.next().is_some()
}

// Only scan outside bracketed groups. Keep the song after an artist-side credit.
fn append_text(output: &mut String, mut text: &str, is_title: bool) {
    if !is_title {
        output.push_str(text);
        return;
    }
    while let Some(index) = text
        .match_indices(' ')
        .map(|(i, _)| i)
        .find(|&i| is_feature(&text[i..]))
    {
        output.push_str(&text[..index]);
        let tail = &text[index..];
        let Some((credit, _)) = split_track(tail) else {
            output.push(' ');
            return;
        };
        text = &tail[credit.len()..];
    }
    output.push_str(text);
}

fn is_presentation_tag(tag: &str) -> bool {
    let mut has_marker = false;
    for word in tag.split(|ch: char| !ch.is_alphanumeric()) {
        if word.is_empty() {
            continue;
        }
        match word.to_ascii_lowercase().as_str() {
            "official" | "video" | "audio" | "lyrics" | "lyric" | "hd" | "hq" | "4k" | "8k"
            | "720p" | "1080p" | "1440p" | "2160p" | "visualizer" | "visualiser" | "mv" => {
                has_marker = true;
            }
            "music" | "with" | "full" | "version" => {}
            _ => return false,
        }
    }
    has_marker
}

fn clean_metadata_field(raw: &str, is_title: bool) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut rest = normalized.as_str();
    while let Some(start) = rest.find(['(', '[']) {
        append_text(&mut cleaned, &rest[..start], is_title);
        let tail = &rest[start..];
        let open = tail.chars().next().unwrap();
        let close = if open == '(' { ')' } else { ']' };
        let mut depth = 0;
        let end = tail.char_indices().find_map(|(index, ch)| {
            if ch == open {
                depth += 1;
            } else if ch == close {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            None
        });
        let Some(end) = end else {
            cleaned.push_str(tail);
            rest = "";
            break;
        };
        let tag = &tail[1..end];
        if is_presentation_tag(tag) || (is_title && is_feature(tag)) {
            cleaned.push(' ');
        } else {
            cleaned.push_str(&tail[..=end]);
        }
        rest = &tail[end + 1..];
    }
    append_text(&mut cleaned, rest, is_title);
    let mut cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    loop {
        let suffix = [" | ", " - ", " – ", " — "].iter().find_map(|separator| {
            cleaned
                .rsplit_once(separator)
                .filter(|(_, tag)| is_presentation_tag(tag))
                .map(|(head, _)| head.trim_end())
        });
        if let Some(head) = suffix {
            cleaned = head.to_string();
        } else if let Some((head, "|" | "-" | "–" | "—")) = cleaned.rsplit_once(' ') {
            cleaned = head.to_string();
        } else if let Some(("|" | "-" | "–" | "—", tail)) = cleaned.split_once(' ') {
            cleaned = tail.to_string();
        } else if matches!(cleaned.as_str(), "|" | "-" | "–" | "—") {
            cleaned.clear();
        } else {
            break;
        }
    }
    cleaned
}

/// Try LRCLIB exact lookup, LRCLIB search, then plain lyrics from lyrics.ovh.
pub fn fetch_lyrics(
    agent: &ureq::Agent,
    title: &str,
    artist: &str,
    duration_sec: i32,
) -> Result<Option<LyricsResult>, String> {
    fetch_lyrics_with_urls(
        agent,
        LRCLIB_URL,
        LYRICS_OVH_URL,
        title,
        artist,
        duration_sec,
    )
}

fn fetch_lyrics_with_urls(
    agent: &ureq::Agent,
    lrclib_base_url: &str,
    lyrics_ovh_base_url: &str,
    title: &str,
    artist: &str,
    duration_sec: i32,
) -> Result<Option<LyricsResult>, String> {
    let (title, artist) = clean_track_metadata(title, artist);
    if title.is_empty() {
        return Ok(None);
    }
    let mut request = agent
        .get(&format!("{lrclib_base_url}/get"))
        .query("track_name", &title);
    if !artist.is_empty() {
        request = request.query("artist_name", &artist);
    }
    if duration_sec > 0 {
        request = request.query("duration", &duration_sec.to_string());
    }
    if let Ok(Some(lyrics)) = request_lyrics(request, duration_sec) {
        return Ok(Some(lyrics));
    }

    let mut request = agent
        .get(&format!("{lrclib_base_url}/search"))
        .query("track_name", &title);
    if !artist.is_empty() {
        request = request.query("artist_name", &artist);
    }
    let search = request_lyrics(request, duration_sec);
    if artist.is_empty() || matches!(search, Ok(Some(_))) {
        return search;
    }

    let url = format!(
        "{lyrics_ovh_base_url}/{}/{}",
        encode_segment(&artist),
        encode_segment(&title)
    );
    let request = agent.get(&url).timeout(Duration::from_secs(4));
    let fallback = request_json(request, "lyrics.ovh", |body| {
        let value: Value = serde_json::from_slice(body)
            .map_err(|error| format!("Invalid lyrics.ovh JSON: {error}"))?;
        Ok(value
            .get("lyrics")
            .and_then(Value::as_str)
            .and_then(plain_result))
    });
    match (search, fallback) {
        (_, Ok(Some(lyrics))) => Ok(Some(lyrics)),
        (Err(error), _) => Err(error),
        (_, result) => result,
    }
}

fn encode_segment(text: &str) -> String {
    const HEX: &[u8] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    encoded
}

fn request_lyrics(
    request: ureq::Request,
    duration_sec: i32,
) -> Result<Option<LyricsResult>, String> {
    request_json(request, "LRCLIB", |body| {
        parse_lrclib_json(body, duration_sec)
    })
}

fn request_json(
    request: ureq::Request,
    provider: &str,
    parse: impl FnOnce(&[u8]) -> Result<Option<LyricsResult>, String>,
) -> Result<Option<LyricsResult>, String> {
    let result = (|| {
        let response = match request
            .set("User-Agent", USER_AGENT)
            .set("Accept", "application/json")
            .call()
        {
            Ok(response) => response,
            Err(ureq::Error::Status(404, _)) => return Ok(None),
            Err(error) => return Err(format!("{provider} request failed: {error}")),
        };
        if response
            .header("Content-Length")
            .and_then(|length| length.parse::<u64>().ok())
            .is_some_and(|length| length > MAX_RESPONSE_BYTES)
        {
            return Err(format!("{provider} response exceeds 256 KiB"));
        }
        let mut body = Vec::new();
        response
            .into_reader()
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(|error| format!("Failed to read {provider} response: {error}"))?;
        if body.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(format!("{provider} response exceeds 256 KiB"));
        }
        parse(&body)
    })();
    // All response/JSON buffers are gone before returning memory to the OS.
    trim_allocator();
    result
}

fn parse_lrclib_record(record: &Value) -> Option<LyricsResult> {
    if record.get("instrumental").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if let Some(raw) = record.get("syncedLyrics").and_then(Value::as_str) {
        let lines = parse_lrc(raw);
        if lines.iter().any(|line| !line.text.is_empty()) {
            return Some(LyricsResult {
                synced: true,
                lines,
            });
        }
    }
    plain_result(record.get("plainLyrics")?.as_str()?)
}

fn plain_result(raw: &str) -> Option<LyricsResult> {
    let lines = parse_plain_lyrics(raw);
    (!lines.is_empty()).then_some(LyricsResult {
        synced: false,
        lines,
    })
}

fn parse_lrclib_json(bytes: &[u8], duration_sec: i32) -> Result<Option<LyricsResult>, String> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|error| format!("Invalid LRCLIB JSON: {error}"))?;
    match &value {
        Value::Object(_) => Ok(parse_lrclib_record(&value)),
        Value::Array(records) => Ok(records
            .iter()
            .filter_map(|record| {
                let lyrics = parse_lrclib_record(record)?;
                let distance = record
                    .get("duration")
                    .and_then(Value::as_f64)
                    .filter(|duration| duration_sec > 0 && *duration >= 0.0)
                    .map_or(f64::INFINITY, |duration| {
                        (duration - f64::from(duration_sec)).abs()
                    });
                Some((lyrics, distance))
            })
            // Within each duration band, prefer sync, proximity, then API order.
            .min_by(|(left, left_distance), (right, right_distance)| {
                (*left_distance > 8.0)
                    .cmp(&(*right_distance > 8.0))
                    .then_with(|| right.synced.cmp(&left.synced))
                    .then_with(|| left_distance.total_cmp(right_distance))
            })
            .map(|(lyrics, _)| lyrics)),
        _ => Err("Invalid LRCLIB response: expected a record or array".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    fn line(time_sec: f64, text: &str) -> LyricLine {
        LyricLine {
            time_sec,
            text: text.to_string(),
            is_rtl: is_rtl_text(text),
        }
    }

    #[test]
    fn parses_timestamp_formats_and_sorts() {
        let lines = parse_lrc(
            "[02:03.456]milliseconds\n[01:02.34]centiseconds\n[00:07]seconds\n[00:01.5]tenths",
        );
        assert_eq!(
            lines,
            vec![
                line(1.5, "tenths"),
                line(7.0, "seconds"),
                line(62.34, "centiseconds"),
                line(123.456, "milliseconds"),
            ]
        );
        assert_eq!(
            parse_lrc("[120:00]long track"),
            vec![line(7200.0, "long track")]
        );
    }

    #[test]
    fn expands_multiple_tags_and_keeps_equal_timestamp_order() {
        assert_eq!(
            parse_lrc("[00:20][00:10.00][00:30.000]chorus\n[00:10]echo"),
            vec![
                line(10.0, "chorus"),
                line(10.0, "echo"),
                line(20.0, "chorus"),
                line(30.0, "chorus"),
            ]
        );
    }

    #[test]
    fn skips_metadata_and_untimed_text_but_preserves_bracketed_lyrics() {
        let raw = "\u{feff}[ar:Artist]\r\n[ti:Title]\n[al:Album]\n[by:Author]\n[re:Editor]\n[ve:1]\n[length:03:30]\nuntimed\n[00:01][Chorus] hello\n[00:02]\n[00:03] [not metadata]";
        assert_eq!(
            parse_lrc(raw),
            vec![
                line(1.0, "[Chorus] hello"),
                line(2.0, ""),
                line(3.0, "[not metadata]"),
            ]
        );
    }

    #[test]
    fn applies_positive_offset_globally_even_when_it_appears_last() {
        assert_eq!(
            parse_lrc("[00:01][00:02]word\n[offset:+250]"),
            vec![line(1.25, "word"), line(2.25, "word")]
        );
    }

    #[test]
    fn applies_negative_offset_and_clamps_before_zero() {
        assert_eq!(
            parse_lrc("[offset:-1500]\n[00:01]early\n[00:02]later"),
            vec![line(0.0, "early"), line(0.5, "later")]
        );
    }

    #[test]
    fn last_valid_offset_wins_and_invalid_offsets_are_ignored() {
        assert_eq!(
            parse_lrc("[offset:+100]\n[offset: 500 ]\n[offset:NaN]\n[offset:99999999999999999999999]\n[00:01]word"),
            vec![line(1.5, "word")]
        );
        assert_eq!(
            parse_lrc("[offset:-0]\n[00:01]word"),
            vec![line(1.0, "word")]
        );
    }

    #[test]
    fn rejects_malformed_or_nonfinite_timestamps_without_panicking() {
        for raw in [
            "",
            "plain text",
            "[00:60]bad",
            "[-01:02]bad",
            "[00:NaN]bad",
            "[00:inf]bad",
            "[00:01e1]bad",
            "[00:01.]bad",
            "[00:01.2345]bad",
            "[00:01.2.3]bad",
            "[00:00:01]bad",
            "[00:01",
            "[שלום]word",
            "[9999999999999999999999999:01]bad",
        ] {
            assert!(parse_lrc(raw).is_empty(), "unexpected timestamp: {raw}");
        }
    }

    #[test]
    fn detects_hebrew_arabic_and_first_strong_direction_per_line() {
        let lines =
            parse_lrc("[00:01]שלום עולם\n[00:02]🔥 مرحبا\n[00:03]Hello שלום\n[00:04]123 !!!");
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines.iter().map(|line| line.is_rtl).collect::<Vec<_>>(),
            vec![true, true, false, false]
        );
        assert_eq!(lines[0].text, "שלום עולם");
        assert_eq!(lines[1].text, "🔥 مرحبا");
    }

    #[test]
    fn parses_plain_lyrics_with_rtl_and_no_timestamps() {
        assert_eq!(
            parse_plain_lyrics("\u{feff}  Hello  \r\n\r\n שלום \nمرحبا\n  "),
            vec![line(-1.0, "Hello"), line(-1.0, "שלום"), line(-1.0, "مرحبا")]
        );
        assert!(parse_plain_lyrics(" \n\r\n").is_empty());
    }

    #[test]
    fn finds_active_line_at_boundaries_and_last_duplicate() {
        let lines = parse_lrc("[00:01]first\n[00:02]second\n[00:02]duplicate\n[00:04]");
        for (position, expected) in [
            (-1.0, None),
            (0.0, None),
            (1.0, Some(0)),
            (1.999, Some(0)),
            (2.0, Some(2)),
            (3.0, Some(2)),
            (4.0, Some(3)),
            (500.0, Some(3)),
            (f64::NEG_INFINITY, None),
            (f64::INFINITY, Some(3)),
            (f64::NAN, None),
        ] {
            assert_eq!(
                active_line_index(&lines, position),
                expected,
                "position {position}"
            );
        }
    }

    #[test]
    fn empty_plain_and_single_line_activation() {
        assert_eq!(active_line_index(&[], 0.0), None);
        assert_eq!(
            active_line_index(&parse_plain_lyrics("hello\nworld"), 10.0),
            None
        );
        let lines = parse_lrc("[00:00]hello");
        assert_eq!(active_line_index(&lines, -0.01), None);
        assert_eq!(active_line_index(&lines, 0.0), Some(0));
        assert_eq!(active_line_index(&lines, 100.0), Some(0));
    }

    #[test]
    fn strips_presentation_tags_case_insensitively() {
        for tag in [
            "Official Video",
            "Official Audio",
            "Official Music Video",
            "Lyrics",
            "Official Lyric Video",
            "HD",
            "HQ",
            "4K",
            "1080p",
            "Visualizer",
            "with lyrics",
            "OFFICIAL VIDEO (HD)",
        ] {
            for title in [format!("Song ({tag})"), format!("Song [{tag}]")] {
                assert_eq!(
                    clean_track_metadata(&title, "Artist"),
                    ("Song".into(), "Artist".into())
                );
            }
        }
        assert_eq!(
            clean_track_metadata(" Song (Lyrics) [Official Audio] (HD) ", " Artist [HQ] "),
            ("Song".into(), "Artist".into())
        );
    }

    #[test]
    fn strips_delimited_suffixes_and_cleans_leftover_separators() {
        for title in [
            "Song | Official Video",
            "Song - Official Audio",
            "Song — Lyrics",
            "Song – HD",
            "Song | (Official Video)",
        ] {
            assert_eq!(clean_track_metadata(title, "Artist").0, "Song");
        }
    }

    #[test]
    fn infers_artist_for_missing_or_placeholder_artists() {
        for artist in [
            "",
            " ",
            "Local",
            " local ",
            "Unknown Artist",
            "UNKNOWN ARTIST",
            "Various Artists",
            "Release - Topic",
            "Release",
        ] {
            assert_eq!(
                clean_track_metadata(" Artist - Song - Part 2 (Official Video)", artist),
                ("Song - Part 2".into(), "Artist".into())
            );
        }
        assert_eq!(
            clean_track_metadata("Artist - Song", "Known"),
            ("Artist - Song".into(), "Known".into())
        );
        assert_eq!(
            clean_track_metadata("Song", "Unknown Artist"),
            ("Song".into(), String::new())
        );
        assert_eq!(clean_track_metadata("", ""), (String::new(), String::new()));
    }

    #[test]
    fn strips_guest_credits_and_keeps_other_groups() {
        for title in [
            "Song (feat. Guest)",
            "Song (ft. X)",
            "Song [feat. Y]",
            "Song [FT. X]",
            "Song (featuring Guest)",
            "Song [Featuring Guest]",
            "Song feat. Z",
            "Song FT. X [Lyrics]",
            "Song Featuring Z",
            "[Lyrics] - Song | (feat. Guest)",
        ] {
            assert_eq!(clean_track_metadata(title, "Artist").0, "Song", "{title}");
        }
        assert_eq!(
            clean_track_metadata("Artist feat. X — Song ft. Y (Live)", "Local"),
            ("Song (Live)".into(), "Artist".into())
        );
    }

    #[test]
    fn cleans_channel_suffixes_without_stripping_artist_names() {
        for suffix in [
            " - Topic",
            " – TOPIC",
            " — topic",
            "VEVO",
            " vevo",
            " Official",
            " Official Channel",
            " Official Music",
            " Music Official",
            " Music Channel",
            "VEVO - Topic",
        ] {
            assert_eq!(
                clean_track_metadata("Song", &format!("Artist{suffix}")).1,
                "Artist"
            );
        }
        for artist in ["Roxy Music", "City Music", "VEVO", "AVEVO", "Official"] {
            assert_eq!(clean_track_metadata("Song", artist).1, artist);
        }
    }

    #[test]
    fn splits_uploader_titles_unless_the_artist_is_already_the_prefix() {
        for channel in [
            "Lyric Cloud",
            "Lyrics Hub",
            "Cool Music TV",
            "Top Records",
            "VEVO",
            "Promo Channel",
            "UploaderVEVO",
        ] {
            for dash in ["-", "—", "–"] {
                assert_eq!(
                    clean_track_metadata(&format!("Björk {dash} Jóga [Lyrics]"), channel),
                    ("Jóga".into(), "Björk".into()),
                    "{channel}"
                );
            }
        }
        assert_eq!(
            clean_track_metadata("ROXY MUSIC - Song", "Roxy Music"),
            ("ROXY MUSIC - Song".into(), "Roxy Music".into())
        );
        assert_eq!(
            clean_track_metadata("Artist - Song", "Musician").0,
            "Artist - Song"
        );
    }

    #[test]
    fn preserves_meaningful_groups_punctuation_and_unicode() {
        for title in [
            "Song (Live)",
            "Song [Remix]",
            "Song (feat. Guest",
            "Song (Live feat. Guest)",
            "Song (Live (Acoustic))",
            "(Music)",
            "שלום (עולם)",
            "Song (unfinished",
        ] {
            assert_eq!(clean_track_metadata(title, "Artist").0, title);
        }
        assert_eq!(
            clean_track_metadata("עומר אדם - שלום [Official Audio]", "Local"),
            ("שלום".into(), "עומר אדם".into())
        );
        assert_eq!(
            clean_track_metadata("  Artist   -   Song ", ""),
            ("Song".into(), "Artist".into())
        );
    }

    #[test]
    fn parses_lrclib_synced_record_before_plain_lyrics() {
        let body = serde_json::json!({
            "id": 1, "instrumental": false,
            "syncedLyrics": "[00:01]שלום\n[00:02]مرحبا",
            "plainLyrics": "plain fallback", "duration": 120.0
        });
        let lyrics = parse_lrclib_json(body.to_string().as_bytes(), 120)
            .unwrap()
            .unwrap();
        assert_eq!(
            lyrics,
            LyricsResult {
                synced: true,
                lines: vec![line(1.0, "שלום"), line(2.0, "مرحبا")]
            }
        );
    }

    #[test]
    fn falls_back_to_plain_for_missing_empty_or_unusable_synced_lyrics() {
        for synced in [
            Value::Null,
            Value::Bool(false),
            Value::from(""),
            Value::from("[ar:Artist]"),
            Value::from("not LRC"),
            Value::from("[00:01]\n[00:02] "),
        ] {
            let body = serde_json::json!({ "syncedLyrics": synced, "plainLyrics": "Hello\nשלום" });
            assert_eq!(
                parse_lrclib_json(body.to_string().as_bytes(), 0).unwrap(),
                Some(LyricsResult {
                    synced: false,
                    lines: vec![line(-1.0, "Hello"), line(-1.0, "שלום")]
                })
            );
        }
        assert!(
            !parse_lrclib_json(br#"{"plainLyrics":"Hello"}"#, 0)
                .unwrap()
                .unwrap()
                .synced
        );
    }

    #[test]
    fn empty_instrumental_and_missing_lyrics_have_no_result() {
        for body in [
            r#"{}"#,
            r#"[]"#,
            r#"{"plainLyrics":null,"syncedLyrics":null}"#,
            r#"{"plainLyrics":" \n "}"#,
            r#"{"instrumental":true,"syncedLyrics":"[00:01]ignore","plainLyrics":"ignore"}"#,
        ] {
            assert_eq!(parse_lrclib_json(body.as_bytes(), 0).unwrap(), None);
        }
    }

    #[test]
    fn rejects_invalid_json_and_wrong_root_shapes() {
        for body in ["", "{bad", "null", "true", "1", "\"lyrics\""] {
            assert!(parse_lrclib_json(body.as_bytes(), 0).is_err());
        }
    }

    #[test]
    fn search_prefers_synced_then_closest_duration_and_skips_unusable_items() {
        let body = serde_json::json!([
            null, 12, {}, {"instrumental": true, "syncedLyrics": "[00:01]instrumental"},
            {"duration": 120, "plainLyrics": "plain"},
            {"duration": 180, "syncedLyrics": "[00:01]farther"},
            {"duration": 121, "syncedLyrics": "[00:02]closest"},
            {"syncedLyrics": "[00:01]unknown duration"}
        ]);
        let lyrics = parse_lrclib_json(body.to_string().as_bytes(), 120)
            .unwrap()
            .unwrap();
        assert!(lyrics.synced);
        assert_eq!(lyrics.lines, vec![line(2.0, "closest")]);
        let lyrics = parse_lrclib_json(body.to_string().as_bytes(), 0)
            .unwrap()
            .unwrap();
        assert_eq!(lyrics.lines, vec![line(1.0, "farther")]);
    }

    #[test]
    fn search_prioritizes_the_eight_second_window_then_sync_then_distance() {
        for (plain, synced, expected) in [
            (122, 150, "plain"),
            (128, 129, "plain"),
            (120, 123, "sync"),
            (120, 112, "sync"),
            (130, 150, "sync"),
        ] {
            let body = serde_json::json!([
                {"duration": plain, "plainLyrics": "plain"},
                {"duration": synced, "syncedLyrics": "[00:01]sync"},
                {"duration": synced + 40, "syncedLyrics": "[00:02]farther"}
            ]);
            let result = parse_lrclib_json(body.to_string().as_bytes(), 120)
                .unwrap()
                .unwrap();
            assert_eq!(result.lines[0].text, expected);
        }
    }

    #[test]
    fn search_keeps_api_order_for_equal_matches_and_can_return_plain() {
        let body =
            br#"[{"duration":10,"plainLyrics":"first"},{"duration":10,"plainLyrics":"second"}]"#;
        assert_eq!(
            parse_lrclib_json(body, 10).unwrap(),
            Some(LyricsResult {
                synced: false,
                lines: vec![line(-1.0, "first")]
            })
        );
    }

    fn mock_server(responses: Vec<String>) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            responses
                .into_iter()
                .map(|response| {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request = String::new();
                    loop {
                        let mut header = String::new();
                        assert_ne!(reader.read_line(&mut header).unwrap(), 0);
                        if header == "\r\n" {
                            break;
                        }
                        request.push_str(&header);
                    }
                    // A capped reader may close before consuming a large response.
                    let _ = stream.write_all(response.as_bytes());
                    request
                })
                .collect()
        });
        (base, handle)
    }

    fn response(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn agent() -> ureq::Agent {
        ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .build()
    }

    #[test]
    fn exact_lookup_sends_encoded_metadata_duration_and_user_agent() {
        let (base, server) = mock_server(vec![response(200, r#"{"syncedLyrics":"[00:01]hello"}"#)]);
        let lyrics =
            fetch_lyrics_with_urls(&agent(), &base, &base, "A&B - Song? #1 (HD)", "Local", 123)
                .unwrap()
                .unwrap();
        assert!(lyrics.synced);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].starts_with(
                "GET /get?track_name=Song%3F+%231&artist_name=A%26B&duration=123 HTTP/1.1\r\n"
            ),
            "{}",
            requests[0]
        );
        assert!(requests[0].to_ascii_lowercase().contains(&format!(
            "user-agent: {}\r\n",
            USER_AGENT.to_ascii_lowercase()
        )));
    }

    #[test]
    fn falls_back_to_search_on_not_found_empty_record_server_error_or_bad_json() {
        for first in [
            response(404, "not found"),
            response(200, "{}"),
            response(500, "error"),
            response(200, "bad JSON"),
        ] {
            let (base, server) =
                mock_server(vec![first, response(200, r#"[{"plainLyrics":"found"}]"#)]);
            let lyrics = fetch_lyrics_with_urls(&agent(), &base, &base, "Song", "Artist", 120)
                .unwrap()
                .unwrap();
            assert_eq!(lyrics.lines, vec![line(-1.0, "found")]);
            let requests = server.join().unwrap();
            assert!(requests[0].starts_with("GET /get?"));
            assert!(requests[1]
                .starts_with("GET /search?track_name=Song&artist_name=Artist HTTP/1.1\r\n"));
        }
    }

    #[test]
    fn omits_unknown_artist_and_duration_and_returns_none_for_no_matches() {
        let (base, server) = mock_server(vec![response(404, ""), response(200, "[]")]);
        assert_eq!(
            fetch_lyrics_with_urls(&agent(), &base, &base, "Song", "Unknown Artist", -1).unwrap(),
            None
        );
        let requests = server.join().unwrap();
        assert!(requests[0].starts_with("GET /get?track_name=Song HTTP/1.1\r\n"));
        assert!(requests[1].starts_with("GET /search?track_name=Song HTTP/1.1\r\n"));
        assert_eq!(
            fetch_lyrics(&agent(), " (Official Audio) ", "", 0).unwrap(),
            None
        );
    }

    #[test]
    fn search_failure_is_reported_as_an_error() {
        for status in [404, 500] {
            let (base, server) = mock_server(vec![
                response(404, ""),
                response(503, "unavailable"),
                response(status, ""),
            ]);
            assert!(
                fetch_lyrics_with_urls(&agent(), &base, &base, "Song", "Artist", 1)
                    .unwrap_err()
                    .contains("503")
            );
            server.join().unwrap();
        }
    }

    #[test]
    fn ovh_fallback_encodes_clean_segments_and_parses_plain_lines() {
        for search in [response(200, "[]"), response(503, "")] {
            let (base, server) = mock_server(vec![
                response(404, ""),
                search,
                response(200, r#"{"lyrics":" Hello \n\n שלום "}"#),
            ]);
            let lyrics = fetch_lyrics_with_urls(
                &agent(),
                &base,
                &format!("{base}/v1"),
                "Jóga #1?% (feat. Guest)",
                "Björk & A/B - Topic",
                120,
            )
            .unwrap();
            assert_eq!(
                lyrics,
                Some(LyricsResult {
                    synced: false,
                    lines: vec![line(-1.0, "Hello"), line(-1.0, "שלום")]
                })
            );
            let requests = server.join().unwrap();
            assert!(
                requests[2].starts_with(
                    "GET /v1/Bj%C3%B6rk%20%26%20A%2FB/J%C3%B3ga%20%231%3F%25 HTTP/1.1\r\n"
                ),
                "{}",
                requests[2]
            );
        }
    }

    #[test]
    fn ovh_missing_or_blank_lyrics_are_a_miss() {
        for reply in [response(404, ""), response(200, r#"{"lyrics":" \n "}"#)] {
            let (base, server) = mock_server(vec![response(404, ""), response(200, "[]"), reply]);
            assert_eq!(
                fetch_lyrics_with_urls(&agent(), &base, &base, "Song", "Artist", 0).unwrap(),
                None
            );
            server.join().unwrap();
        }
    }

    #[test]
    fn caps_declared_and_undeclared_response_bodies() {
        let body = " ".repeat(MAX_RESPONSE_BYTES as usize + 1);
        for reply in [
            response(200, &body),
            format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}"),
        ] {
            let (base, server) = mock_server(vec![
                reply.clone(),
                response(404, ""),
                response(200, "[]"),
                reply,
            ]);
            let error = request_lyrics(agent().get(&base), 0).unwrap_err();
            assert!(error.contains("256 KiB"), "{error}");
            let error =
                fetch_lyrics_with_urls(&agent(), &base, &base, "Song", "Artist", 0).unwrap_err();
            assert!(
                error.contains("lyrics.ovh response exceeds 256 KiB"),
                "{error}"
            );
            server.join().unwrap();
        }
    }

    #[test]
    fn accepts_response_at_exactly_the_limit() {
        let mut body = r#"{"plainLyrics":"hello"}"#.to_string();
        body.extend(std::iter::repeat_n(
            ' ',
            MAX_RESPONSE_BYTES as usize - body.len(),
        ));
        let (base, server) = mock_server(vec![response(200, &body)]);
        let lyrics = request_lyrics(agent().get(&base), 0).unwrap().unwrap();
        assert_eq!(lyrics.lines, vec![line(-1.0, "hello")]);
        server.join().unwrap();
    }
}
