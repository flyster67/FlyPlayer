use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use serde_json::{json, Value};

use crate::jam::{self, JamPayload};
use crate::local::{compute_file_fingerprint, LocalIndex};
use crate::playlist_share::{self, DecodedPlaylist, ExtractedPlaylist, SharedEntry};
use crate::types::{Playlist, Track};
use crate::{lyrics, search};

fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../test_fixtures")
        .join(format!("{name}.json"));
    serde_json::from_slice(&fs::read(&path).unwrap_or_else(|error| {
        panic!("cannot read {}: {error}", path.display());
    }))
    .unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn items(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

fn urls(tracks: &[Track]) -> Value {
    json!(tracks.iter().map(|track| &track.url).collect::<Vec<_>>())
}

#[test]
fn gp1_share_codes() {
    let data = fixture("gp1_share_codes");
    let matched = &data["matched_local"];
    let unmatched = &data["unmatched_local"];
    let content = text(&matched["content"]).as_bytes();
    assert!(content.is_ascii());
    assert_eq!(content.len() as u64, matched["byte_size"].as_u64().unwrap());
    let hash = content.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    });
    let fingerprint = text(&matched["expected_fingerprint"]);
    assert_eq!(fingerprint.len(), 16);
    assert_eq!(format!("{hash:016x}"), fingerprint);

    let _job = crate::fs_safe::TempJobDir::new("fixture-parity-gp1").unwrap();
    let path = _job.path().join("local.mp3");
    fs::write(&path, content).unwrap();
    assert_eq!(
        compute_file_fingerprint(&path).unwrap(),
        (
            matched["byte_size"].as_u64().unwrap(),
            fingerprint.to_string()
        )
    );
    let local = Track {
        id: text(&matched["id"]).into(),
        title: text(&matched["title"]).into(),
        url: path.to_str().unwrap().into(),
        source: "Local".into(),
        ..Default::default()
    };
    let remote_tracks: Vec<Track> = serde_json::from_value(data["remote_tracks"].clone()).unwrap();
    let mut tracks = remote_tracks.clone();
    tracks.push(local.clone());
    tracks.push(Track {
        title: text(&unmatched["title"]).into(),
        url: text(&data["forbidden_path_fragment"]).into(),
        source: "Local".into(),
        ..Default::default()
    });
    let encoded = playlist_share::encode_playlist(&Playlist {
        name: text(&data["playlist_name"]).into(),
        tracks,
        ..Default::default()
    });
    let encoded_payload = encoded.strip_prefix("GP1:").unwrap();
    let alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut accumulator = 0_u32;
    let mut bit_count = 0;
    let mut decoded_bytes = Vec::new();
    for character in encoded_payload.chars() {
        accumulator = (accumulator << 6) | alphabet.find(character).unwrap() as u32;
        bit_count += 6;
        if bit_count >= 8 {
            bit_count -= 8;
            decoded_bytes.push((accumulator >> bit_count) as u8);
        }
    }
    let decoded_text = String::from_utf8(decoded_bytes).unwrap();
    assert!(!decoded_text.contains(text(&data["forbidden_path_fragment"])));
    assert!(!decoded_text.contains(path.to_str().unwrap()));
    let compact: Value = serde_json::from_str(&decoded_text).unwrap();
    assert_eq!(compact[0], data["playlist_name"]);
    assert_eq!(items(&compact[1]).len(), 4);
    for (entry, track) in items(&compact[1]).iter().zip(&remote_tracks) {
        assert_eq!(
            entry,
            &json!([
                track.id,
                track.title,
                track.artist,
                track.url,
                track.art_url,
                track.duration,
                if track.source == "SoundCloud" {
                    "soundcloud"
                } else {
                    "ytmusic"
                }
            ])
        );
    }
    assert_eq!(compact[1][2][7], matched["byte_size"]);
    assert_eq!(compact[1][2][8], matched["expected_fingerprint"]);
    for index in [2, 3] {
        for field in [0, 2, 3, 4] {
            assert_eq!(compact[1][index][field], "");
        }
        assert_eq!(compact[1][index][6], "local");
    }
    let decoded = playlist_share::decode_share_code(&encoded).unwrap();
    assert_eq!(decoded.name, text(&data["playlist_name"]));
    assert_eq!(decoded.entries.len(), 4);
    let mut index = LocalIndex::from_tracks(std::slice::from_ref(&local));
    let resolved = playlist_share::resolve_decoded_playlist(decoded, &mut index);
    assert_eq!(resolved.playlist.tracks.len(), 3);
    for (actual, expected) in resolved.playlist.tracks.iter().zip(&remote_tracks) {
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }
    assert_eq!(resolved.playlist.tracks[2].url, local.url);

    let unresolved = playlist_share::resolve_decoded_playlist(
        DecodedPlaylist {
            name: text(&data["playlist_name"]).into(),
            entries: vec![SharedEntry::Local {
                name: text(&unmatched["title"]).into(),
                byte_size: unmatched["byte_size"].as_u64().unwrap(),
                fingerprint: text(&unmatched["fingerprint"]).into(),
            }],
        },
        &mut index,
    );
    assert!(unresolved.playlist.tracks.is_empty());
    assert_eq!(resolved.skipped_notices, unresolved.skipped_notices);
    assert_eq!(
        unresolved.skipped_notices,
        vec![text(&unmatched["expected_desktop_skip_notice"])]
    );
    assert_eq!(
        unresolved.skipped_notices[0],
        format!(
            "Did not transfer song: ({})---- because it was local",
            text(&unmatched["expected_sanitized_name"])
        )
    );
}

#[test]
fn url_list_import() {
    let data = fixture("url_list_import");
    let valid = &data["valid_list_case"];
    let parsed = playlist_share::extract_url_list_checked(text(&valid["raw"])).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), valid["url_list"]);
    match playlist_share::extract_from_text(text(&valid["raw"])).unwrap() {
        ExtractedPlaylist::UrlList(list) => assert_eq!(json!(list), valid["url_list"]),
        other => panic!("expected URL list, got {other:?}"),
    }
    for case in std::iter::once(&data["duplicate_pair_case"]).chain(items(&data["rejected_cases"]))
    {
        let parsed = playlist_share::extract_url_list_checked(text(&case["raw"])).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), case["url_list"]);
    }
    let duplicate = &data["duplicate_pair_case"];
    match playlist_share::extract_from_text(text(&duplicate["raw"])).unwrap() {
        ExtractedPlaylist::Url(url) => assert_eq!(url, text(&duplicate["single_url"])),
        other => panic!("expected single URL fallback, got {other:?}"),
    }
    let cap = data["max_urls"].as_u64().unwrap() as usize;
    assert_eq!(cap, 500);
    let lines: Vec<_> = (0..=cap)
        .map(|index| format!("{}{index}", text(&data["cap_template_prefix"])))
        .collect();
    let at_cap = playlist_share::extract_url_list_checked(&lines[..cap].join("\n"))
        .unwrap()
        .unwrap();
    assert_eq!(at_cap, lines[..cap]);
    let over_cap = lines.join("\n");
    for error in [
        playlist_share::extract_url_list_checked(&over_cap).unwrap_err(),
        playlist_share::extract_from_text(&over_cap).unwrap_err(),
    ] {
        assert!(error.contains(&cap.to_string()));
    }
}

#[test]
fn jam_frames() {
    let data = fixture("jam_frames");
    assert_eq!(
        jam::jam_topic(text(&data["room_code"])),
        text(&data["expected_topic"])
    );
    assert_eq!(
        jam::parse_jam_code(text(&data["room_code"])).as_deref(),
        data["room_code"].as_str()
    );
    let threshold = data["drift_threshold_secs"].as_f64().unwrap();
    assert_eq!(threshold, 1.5);
    assert!(!jam::should_nudge_seek(0.0, threshold));
    assert!(jam::should_nudge_seek(0.0, threshold + 0.001));
    for name in ["playing_host", "paused_host", "local_track_payload"] {
        let payload: JamPayload = serde_json::from_value(data[name].clone()).unwrap();
        let expected = if name == "local_track_payload" {
            &data["expected_local_wire"]
        } else {
            &data[name]
        };
        let wire = serde_json::to_string(&payload).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&wire).unwrap(), *expected);
        let decoded: JamPayload = serde_json::from_str(&wire).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), *expected);
    }
    for case in items(&data["drift_cases"]) {
        let payload: JamPayload =
            serde_json::from_value(data[text(&case["host"])].clone()).unwrap();
        let target = jam::compute_target_position(&payload, case["now_ms"].as_u64().unwrap());
        assert_eq!(target, case["expected_target_pos"].as_f64().unwrap());
        assert_eq!(
            jam::should_nudge_seek(case["current_pos"].as_f64().unwrap(), target),
            case["expected_should_nudge"].as_bool().unwrap()
        );
    }
    let ordering = &data["timestamp_ordering"];
    let frames: Vec<JamPayload> = serde_json::from_value(ordering["frames"].clone()).unwrap();
    for (frame, expected) in frames.iter().zip(items(&ordering["frames"])) {
        assert_eq!(serde_json::to_value(frame).unwrap(), *expected);
    }
    assert_eq!(
        frames
            .into_iter()
            .fold(None, |current, incoming| {
                Some(crate::jam::select_newer_frame(current, incoming))
            })
            .unwrap()
            .updated_at_ms,
        ordering["expected_winner_updated_at_ms"].as_u64().unwrap()
    );
}

#[test]
fn soundcloud_edge_cases() {
    let data = fixture("soundcloud_edge_cases");
    for name in ["full_progressive_over_preview", "full_hls_over_preview"] {
        let case = &data[name];
        let selected = search::select_soundcloud_transcoding(&case["resolve_json"]).unwrap();
        assert_eq!(selected.0, text(&case["expected_url"]));
    }
    let collection = &data["blocked_and_stub_collection"];
    let (tracks, next) =
        search::FIXTURE_PARSE_SOUNDCLOUD_TRACKS_JSON(&bytes(&collection["collection_json"]), 500);
    assert_eq!(urls(&tracks), collection["expected_urls"]);
    assert_eq!(next, None);
    let set = search::parse_soundcloud_set_json(&bytes(&collection["set_json"])).unwrap();
    let result = search::hydrate_soundcloud_set(
        set,
        &AtomicBool::new(false),
        |ids| {
            assert_eq!(ids, &[105]);
            Ok(bytes(&json!([])))
        },
        None,
    )
    .unwrap();
    assert_eq!(result.title, text(&collection["expected_set_title"]));
    assert_eq!(urls(&result.tracks), collection["expected_set_urls"]);
    assert_eq!(
        result.skipped_count as u64,
        collection["expected_set_skipped"].as_u64().unwrap()
    );
    let classification = &data["set_url_classification"];
    for (name, expected) in [("valid_set_urls", true), ("non_set_urls", false)] {
        for url in items(&classification[name]) {
            assert_eq!(
                playlist_share::is_soundcloud_set_url(text(url)),
                expected,
                "{url}"
            );
        }
    }
}

fn playlist_video(id: &str) -> Value {
    json!({"playlistVideoRenderer": {"videoId": id, "title": {"runs": [{"text": format!("Fixture {id}")}]}}})
}

#[test]
fn youtube_continuations() {
    let data = fixture("youtube_continuations");
    assert_eq!(
        search::MAX_PLAYLIST_IMPORT_TRACKS as u64,
        data["max_tracks"].as_u64().unwrap()
    );
    let first = search::parse_innertube_playlist_page(&bytes(&data["page1_json"])).unwrap();
    assert_eq!(first.title, text(&data["expected_title"]));
    assert_eq!(
        first.continuation.as_deref(),
        data["expected_page1_token"].as_str()
    );
    assert_eq!(
        first.skipped_count as u64,
        data["expected_page1_skipped"].as_u64().unwrap()
    );
    assert_eq!(
        first
            .tracks
            .iter()
            .map(|track| track.id.as_str())
            .collect::<Vec<_>>(),
        ["vid00000001", "vid00000002", "vid00000003"]
    );
    let second = search::parse_innertube_playlist_page(&bytes(&data["page2_json"])).unwrap();
    assert_eq!(second.continuation, None);
    assert_eq!(second.skipped_count, 0);
    assert_eq!(
        second
            .tracks
            .iter()
            .map(|track| track.id.as_str())
            .collect::<Vec<_>>(),
        ["vid00000002", "vid00000003", "vid00000004", "vid00000005"]
    );
    let cancel = AtomicBool::new(false);
    let mut calls = 0;
    let result = search::import_innertube_playlist_pages(
        &cancel,
        |token| {
            calls += 1;
            match calls {
                1 => {
                    assert_eq!(token, None);
                    Ok(bytes(&data["page1_json"]))
                }
                2 => {
                    assert_eq!(token, data["expected_page1_token"].as_str());
                    Ok(bytes(&data["page2_json"]))
                }
                _ => panic!("unexpected third page"),
            }
        },
        None,
    )
    .unwrap();
    assert_eq!(calls, 2);
    assert_eq!(result.title, text(&data["expected_title"]));
    assert_eq!(
        result.skipped_count as u64,
        data["expected_page1_skipped"].as_u64().unwrap()
    );
    assert_eq!(
        json!(result
            .tracks
            .iter()
            .map(|track| &track.id)
            .collect::<Vec<_>>()),
        data["expected_deduped_ids"]
    );

    let cap = &data["cap_case"];
    let page_size = cap["page_size"].as_u64().unwrap();
    let start = cap["second_page_start"].as_u64().unwrap();
    let prefix = text(&cap["id_prefix"]);
    let mut calls = 0;
    let capped = search::import_innertube_playlist_pages(&cancel, |token| {
        calls += 1;
        let start = match calls {
            1 => { assert_eq!(token, None); 0 }
            2 => { assert_eq!(token, data["expected_page1_token"].as_str()); start }
            _ => panic!("unexpected third cap page"),
        };
        let mut contents: Vec<_> = (start..start + page_size)
            .map(|index| playlist_video(&format!("{prefix}{index:07}"))).collect();
        if calls == 1 {
            contents.push(json!({"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": data["expected_page1_token"]}}}}));
        }
        Ok(bytes(&json!({"contents": contents})))
    }, None).unwrap();
    assert_eq!(calls, 2);
    assert_eq!(
        capped.tracks.len() as u64,
        cap["expected_count"].as_u64().unwrap()
    );
    assert_eq!(
        capped.tracks.len() as u64,
        data["max_tracks"].as_u64().unwrap()
    );
    assert_eq!(
        capped.tracks.last().unwrap().id,
        text(&cap["expected_last_id"])
    );
    for (index, track) in capped.tracks.iter().enumerate() {
        assert_eq!(track.id, format!("{prefix}{index:07}"));
    }
}

#[test]
fn lyrics_and_rtl() {
    let data = fixture("lyrics_and_rtl");
    for case in items(&data["clean_metadata_cases"]) {
        assert_eq!(
            lyrics::clean_track_metadata(text(&case["title"]), text(&case["artist"])),
            (
                text(&case["expected_title"]).into(),
                text(&case["expected_artist"]).into()
            ),
            "{case}"
        );
    }
    let lines = lyrics::parse_lrc(text(&data["lrc_sample"]));
    assert_eq!(lines.len(), items(&data["expected_lines"]).len());
    for (line, expected) in lines.iter().zip(items(&data["expected_lines"])) {
        assert_eq!(line.time_sec, expected["time_secs"].as_f64().unwrap());
        assert_eq!(line.text, text(&expected["text"]));
        assert_eq!(line.is_rtl, expected["is_rtl"].as_bool().unwrap());
    }
    for case in items(&data["active_index_cases"]) {
        let actual = lyrics::active_line_index(&lines, case["position_secs"].as_f64().unwrap())
            .map_or(-1, |index| index as i64);
        assert_eq!(actual, case["expected_index"].as_i64().unwrap());
    }
    for case in items(&data["rtl_text_cases"]) {
        assert_eq!(
            search::is_rtl_text(text(&case["text"])),
            case["expected"].as_bool().unwrap(),
            "{case}"
        );
    }
    for case in items(&data["rtl_track_cases"]) {
        assert_eq!(
            search::is_rtl_track(text(&case["title"]), text(&case["artist"])),
            case["expected"].as_bool().unwrap(),
            "{case}"
        );
    }
}
