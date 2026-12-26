//! Listening statistics persisted on demand. Keep failed deltas until a successful flush.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::search::is_rtl_text;
use crate::types::Track;

// Serialize read/modify/write and retain failed deltas across track changes.
// Aggregate by track and artist so repeats during an outage use bounded space.
type Pending = BTreeMap<(String, String), TrackStats>;
static PENDING: Mutex<BTreeMap<PathBuf, Pending>> = Mutex::new(BTreeMap::new());

#[derive(Debug, Default, Deserialize, Serialize)]
struct StatsStore {
    total_plays: u64,
    // Preserve fractional seconds across flushes; summaries expose whole seconds.
    total_seconds: f64,
    #[serde(default)]
    tracks: BTreeMap<String, TrackStats>,
    #[serde(default)]
    artists: BTreeMap<String, ArtistStats>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct TrackStats {
    title: String,
    artist: String,
    source: String,
    plays: u64,
    total_seconds: f64,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct ArtistStats {
    plays: u64,
    total_seconds: f64,
}

/// Uses the same platform configuration directory as `Storage::new_default()`.
pub fn default_stats_path() -> PathBuf {
    #[cfg(windows)]
    let base = env::var_os("APPDATA")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    #[cfg(unix)]
    let base = match env::var_os("XDG_CONFIG_HOME") {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        _ => env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(".config"))
            .unwrap_or_else(|| PathBuf::from(".config")),
    };
    base.join("flyplayer").join("stats.json")
}

#[derive(Debug, Default)]
pub struct ActivePlayTracker {
    track_key: String,
    title: String,
    artist: String,
    source: String,
    duration_secs: f64,
    last_pos: Option<f64>,
    accumulated_secs: f64,
    queued_secs: f64,
    counted: bool,
}

impl ActivePlayTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn start_track(&mut self, track: &Track, stats_path: &Path) {
        self.flush_remaining(stats_path);
        *self = Self {
            track_key: if track.id.is_empty() {
                track.url.clone()
            } else {
                track.id.clone()
            },
            title: track.title.clone(),
            artist: track.artist.clone(),
            source: track.source.as_str().to_string(),
            duration_secs: track.duration.max(0) as f64,
            ..Self::default()
        };
    }

    pub fn set_duration(&mut self, duration_secs: f64) {
        if duration_secs.is_finite() && duration_secs > 0.0 {
            self.duration_secs = duration_secs;
        }
    }

    pub fn on_position(&mut self, pos: f64, is_playing: bool, stats_path: &Path) {
        if self.track_key.is_empty() || !pos.is_finite() || pos < 0.0 {
            return;
        }
        if !is_playing {
            self.last_pos = Some(pos);
            return;
        }
        if let Some(prev) = self.last_pos {
            let dt = pos - prev;
            if 0.0 < dt && dt <= 2.5 {
                self.accumulated_secs += dt;
            }
        }
        self.last_pos = Some(pos);
        if !self.counted && self.accumulated_secs >= 30.0 {
            self.counted = true;
            self.persist(stats_path, true);
        }
    }

    pub fn on_finished(&mut self, stats_path: &Path) {
        if self.track_key.is_empty() {
            return;
        }
        if !self.counted
            && self.duration_secs > 0.0
            && self.accumulated_secs >= self.duration_secs * 0.5
        {
            self.counted = true;
            self.persist(stats_path, true);
        } else {
            self.flush_remaining(stats_path);
        }
        *self = Self::default();
    }

    pub fn flush_remaining(&mut self, stats_path: &Path) {
        self.persist(stats_path, false);
    }

    fn persist(&mut self, path: &Path, count_play: bool) {
        let mut pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
        if self.counted && self.accumulated_secs > self.queued_secs {
            let deltas = pending.entry(path.to_owned()).or_default();
            let delta = deltas
                .entry((self.track_key.clone(), self.artist.clone()))
                .or_default();
            delta.title.clone_from(&self.title);
            delta.source.clone_from(&self.source);
            delta.plays = delta.plays.saturating_add(u64::from(count_play));
            delta.total_seconds += self.accumulated_secs - self.queued_secs;
            self.queued_secs = self.accumulated_secs;
        }
        let Some(deltas) = pending.get(path) else {
            return;
        };
        match apply_deltas(path, deltas) {
            Ok(()) => {
                pending.remove(path);
            }
            Err(error) => eprintln!("Failed to save listening statistics: {error}"),
        }
    }
}

fn apply_deltas(path: &Path, deltas: &Pending) -> io::Result<()> {
    let mut store = load_store(path)?;
    for ((key, artist_name), delta) in deltas {
        let plays = delta.plays;
        let seconds = delta.total_seconds;
        store.total_plays = store.total_plays.saturating_add(plays);
        store.total_seconds += seconds;
        let track = store.tracks.entry(key.clone()).or_default();
        track.title.clone_from(&delta.title);
        track.artist.clone_from(artist_name);
        track.source.clone_from(&delta.source);
        track.plays = track.plays.saturating_add(plays);
        track.total_seconds += seconds;
        let name = artist_name.trim();
        if is_known_artist(name) {
            let artist = store.artists.entry(name.to_string()).or_default();
            artist.plays = artist.plays.saturating_add(plays);
            artist.total_seconds += seconds;
        }
    }
    write_store(path, &store)
}

#[derive(Debug, PartialEq, Eq)]
pub struct WrappedTrack {
    pub title: String,
    pub artist: String,
    pub source: String,
    pub plays: u64,
    pub total_seconds: u64,
    pub is_rtl: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct WrappedArtist {
    pub name: String,
    pub plays: u64,
    pub total_seconds: u64,
    pub is_rtl: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct WrappedSummary {
    pub total_plays: u64,
    pub total_minutes: u64,
    pub formatted_time: String,
    pub top_tracks: Vec<WrappedTrack>,
    pub top_artists: Vec<WrappedArtist>,
}

pub fn format_listening_time(total_seconds: u64) -> String {
    let minutes = total_seconds / 60;
    if minutes < 60 {
        format!("{minutes}m")
    } else {
        format!("{}h {}m", minutes / 60, minutes % 60)
    }
}

pub fn load_wrapped_summary(path: &Path) -> WrappedSummary {
    let store = load_store(path).unwrap_or_else(|err| {
        eprintln!("Cannot load listening statistics: {err}");
        StatsStore::default()
    });
    let mut top_tracks: Vec<_> = store
        .tracks
        .into_values()
        .map(|track| WrappedTrack {
            is_rtl: is_rtl_text(&track.title),
            title: track.title,
            artist: track.artist,
            source: track.source,
            plays: track.plays,
            total_seconds: track.total_seconds as u64,
        })
        .collect();
    top_tracks.sort_by(|a, b| {
        b.plays
            .cmp(&a.plays)
            .then_with(|| b.total_seconds.cmp(&a.total_seconds))
            .then_with(|| a.title.cmp(&b.title))
    });
    top_tracks.truncate(10);

    let mut top_artists: Vec<_> = store
        .artists
        .into_iter()
        .filter(|(name, _)| is_known_artist(name))
        .map(|(name, artist)| WrappedArtist {
            is_rtl: is_rtl_text(&name),
            name,
            plays: artist.plays,
            total_seconds: artist.total_seconds as u64,
        })
        .collect();
    top_artists.sort_by(|a, b| {
        b.plays
            .cmp(&a.plays)
            .then_with(|| b.total_seconds.cmp(&a.total_seconds))
            .then_with(|| a.name.cmp(&b.name))
    });
    top_artists.truncate(10);

    let total_seconds = store.total_seconds as u64;
    WrappedSummary {
        total_plays: store.total_plays,
        total_minutes: total_seconds / 60,
        formatted_time: format_listening_time(total_seconds),
        top_tracks,
        top_artists,
    }
}

pub fn reset_stats(path: &Path) -> io::Result<()> {
    let mut pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
    write_store(path, &StatsStore::default())?;
    pending.remove(path);
    Ok(())
}

fn is_known_artist(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty() && !name.eq_ignore_ascii_case("Unknown Artist")
}

fn load_store(path: &Path) -> io::Result<StatsStore> {
    match fs::read(path) {
        // Serde also accepts positional arrays for structs with defaults.
        Ok(data) if data.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') => Err(
            io::Error::new(io::ErrorKind::InvalidData, "expected a stats object"),
        ),
        Ok(data) => serde_json::from_slice(&data)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(StatsStore::default()),
        Err(err) => Err(err),
    }
}

fn write_store(path: &Path, store: &StatsStore) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let data = serde_json::to_vec_pretty(store).map_err(io::Error::other)?;
    let temp = parent.join(format!(".stats.json.tmp.{}", std::process::id()));
    let result = fs::write(&temp, data).and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = env::temp_dir().join(format!(
                "flyplayer-stats-{}-{nanos}-{}",
                std::process::id(),
                TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> PathBuf {
            self.0.join("stats.json")
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn track(id: &str, artist: &str, duration: i32) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            artist: artist.into(),
            url: format!("https://example.test/{id}"),
            duration,
            source: "YouTube".into(),
            ..Track::default()
        }
    }

    fn listen(tracker: &mut ActivePlayTracker, start: u32, end: u32, path: &Path) {
        for pos in start..=end {
            tracker.on_position(f64::from(pos), true, path);
        }
    }

    fn play(tracker: &mut ActivePlayTracker, track: &Track, seconds: u32, path: &Path) {
        tracker.start_track(track, path);
        listen(tracker, 0, seconds, path);
        tracker.on_finished(path);
    }

    fn assert_empty(path: &Path) {
        let summary = load_wrapped_summary(path);
        assert_eq!(summary.total_plays, 0);
        assert_eq!(summary.total_minutes, 0);
        assert_eq!(summary.formatted_time, "0m");
        assert!(summary.top_tracks.is_empty());
        assert!(summary.top_artists.is_empty());
    }

    fn assert_idle(tracker: &ActivePlayTracker) {
        assert!(tracker.track_key.is_empty());
        assert!(tracker.title.is_empty());
        assert!(tracker.artist.is_empty());
        assert!(tracker.source.is_empty());
        assert_eq!(tracker.duration_secs, 0.0);
        assert_eq!(tracker.last_pos, None);
        assert_eq!(tracker.accumulated_secs, 0.0);
        assert_eq!(tracker.queued_secs, 0.0);
        assert!(!tracker.counted);
    }

    #[test]
    fn default_path_honors_platform_environment_and_fallbacks() {
        const EXPECTED_PATH: &str = "FLYPLAYER_STATS_TEST_EXPECTED_PATH";
        if let Some(expected) = env::var_os(EXPECTED_PATH) {
            assert_eq!(default_stats_path(), PathBuf::from(expected));
            return;
        }

        #[cfg(unix)]
        let cases = [
            (Some("/xdg"), Some("/listener"), "/xdg/flyplayer/stats.json"),
            (
                Some(""),
                Some("/listener"),
                "/listener/.config/flyplayer/stats.json",
            ),
            (
                None,
                Some("/listener"),
                "/listener/.config/flyplayer/stats.json",
            ),
            (None, None, ".config/flyplayer/stats.json"),
        ];
        #[cfg(windows)]
        let cases: [(Option<&str>, Option<&str>, &str); 3] = [
            (
                Some("C:\\Config"),
                None,
                "C:\\Config\\flyplayer\\stats.json",
            ),
            (Some(""), None, ".\\flyplayer\\stats.json"),
            (None, None, ".\\flyplayer\\stats.json"),
        ];
        for (config, home, expected) in cases {
            let mut command = std::process::Command::new(env::current_exe().unwrap());
            command
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(EXPECTED_PATH, expected);
            #[cfg(unix)]
            let config_var = "XDG_CONFIG_HOME";
            #[cfg(windows)]
            let config_var = "APPDATA";
            command.env_remove(config_var).env_remove("HOME");
            if let Some(config) = config {
                command.env(config_var, config);
            }
            if let Some(home) = home {
                command.env("HOME", home);
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{output:?}");
        }
    }

    #[test]
    fn idle_and_unidentified_tracks_do_not_write_stats() {
        let dir = TestDir::new();
        let path = dir.path();
        let mut tracker = ActivePlayTracker::new();
        assert_idle(&tracker);
        assert_idle(&ActivePlayTracker::default());
        listen(&mut tracker, 0, 60, &path);
        tracker.on_finished(&path);
        tracker.flush_remaining(&path);
        assert_idle(&tracker);
        tracker.start_track(&Track::default(), &path);
        listen(&mut tracker, 0, 60, &path);
        tracker.on_finished(&path);
        assert_idle(&tracker);
        assert!(!path.exists());
    }

    #[test]
    fn counts_once_at_thirty_seconds_and_flushes_on_finish() {
        let dir = TestDir::new();
        let path = dir.path();
        let mut tracker = ActivePlayTracker::new();
        tracker.start_track(&track("Song", "Artist", 200), &path);
        for tick in 0..120 {
            tracker.on_position(f64::from(tick) / 4.0, true, &path);
        }
        assert!(!tracker.counted);
        assert!(!path.exists());
        tracker.on_position(30.0, true, &path);
        assert!(tracker.counted);
        assert_eq!(tracker.queued_secs, 30.0);
        let store = load_store(&path).unwrap();
        assert_eq!(store.total_plays, 1);
        assert_eq!(store.total_seconds, 30.0);
        assert_eq!(store.tracks["Song"].plays, 1);
        assert_eq!(store.artists["Artist"].total_seconds, 30.0);

        listen(&mut tracker, 30, 35, &path);
        assert_eq!(load_store(&path).unwrap().total_seconds, 30.0);
        tracker.on_finished(&path);
        tracker.on_finished(&path);
        tracker.flush_remaining(&path);
        let summary = load_wrapped_summary(&path);
        assert_eq!(summary.total_plays, 1);
        assert_eq!(summary.top_tracks[0].total_seconds, 35);
        assert_eq!(summary.top_tracks[0].artist, "Artist");
        assert_eq!(summary.top_tracks[0].source, "YouTube");
        assert_eq!(summary.top_artists[0].plays, 1);
        assert_eq!(summary.top_artists[0].total_seconds, 35);
        assert_idle(&tracker);
    }

    #[test]
    fn short_tracks_count_only_on_eof_at_half_duration() {
        for (duration, seconds) in [(20, 10), (40, 20), (50, 25)] {
            let dir = TestDir::new();
            let path = dir.path();
            let mut tracker = ActivePlayTracker::new();
            tracker.start_track(&track("Short", "Artist", duration), &path);
            listen(&mut tracker, 0, seconds, &path);
            assert!(!path.exists());
            tracker.on_finished(&path);
            let store = load_store(&path).unwrap();
            assert_eq!(store.total_plays, 1);
            assert_eq!(store.total_seconds, f64::from(seconds));
            assert_eq!(store.tracks["Short"].plays, 1);
            assert_eq!(store.artists["Artist"].plays, 1);
            assert_idle(&tracker);
        }
    }

    #[test]
    fn skips_and_finishes_below_threshold_do_not_count() {
        for (duration, seconds, finished) in [
            (200, 29, false),
            (20, 10, false),
            (20, 9, true),
            (40, 19, true),
            (0, 29, true),
            (-10, 29, true),
        ] {
            let dir = TestDir::new();
            let path = dir.path();
            let mut tracker = ActivePlayTracker::new();
            tracker.start_track(&track("Skipped", "Artist", duration), &path);
            listen(&mut tracker, 0, seconds, &path);
            tracker.flush_remaining(&path);
            if finished {
                tracker.on_finished(&path);
                assert_idle(&tracker);
            } else {
                tracker.start_track(&track("Next", "Artist", 200), &path);
                assert_eq!(tracker.accumulated_secs, 0.0);
            }
            assert!(!path.exists());
            assert_empty(&path);
        }
    }

    #[test]
    fn duration_updates_accept_only_finite_positive_values() {
        let dir = TestDir::new();
        let path = dir.path();
        let mut tracker = ActivePlayTracker::new();
        tracker.start_track(&track("Resolved", "Artist", -10), &path);
        assert_eq!(tracker.duration_secs, 0.0);
        tracker.set_duration(1.0);
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            tracker.set_duration(invalid);
            assert_eq!(tracker.duration_secs, 1.0);
        }
        tracker.on_position(0.0, true, &path);
        tracker.on_position(0.5, true, &path);
        tracker.on_finished(&path);
        let store = load_store(&path).unwrap();
        assert_eq!(store.total_plays, 1);
        assert_eq!(store.total_seconds, 0.5);
        assert_eq!(store.tracks["Resolved"].total_seconds, 0.5);
    }

    #[test]
    fn pause_resume_and_duplicate_positions_do_not_inflate_time() {
        let dir = TestDir::new();
        let path = dir.path();
        let mut tracker = ActivePlayTracker::new();
        tracker.start_track(&track("Paused", "Artist", 200), &path);
        listen(&mut tracker, 0, 10, &path);
        for pos in [10.0, 10.0, 50.0, 100.0] {
            tracker.on_position(pos, false, &path);
        }
        assert_eq!(tracker.accumulated_secs, 10.0);
        assert_eq!(tracker.last_pos, Some(100.0));
        listen(&mut tracker, 100, 120, &path);
        assert_eq!(tracker.accumulated_secs, 30.0);
        assert_eq!(load_store(&path).unwrap().total_seconds, 30.0);
        tracker.on_position(120.0, false, &path);
        tracker.on_position(120.0, true, &path);
        tracker.on_position(121.0, true, &path);
        tracker.on_finished(&path);
        let store = load_store(&path).unwrap();
        assert_eq!(store.total_plays, 1);
        assert_eq!(store.total_seconds, 31.0);
    }

    #[test]
    fn seeks_do_not_count_but_playback_after_them_does() {
        let dir = TestDir::new();
        let path = dir.path();
        let mut tracker = ActivePlayTracker::new();
        tracker.start_track(&track("Seeking", "Artist", 200), &path);
        listen(&mut tracker, 0, 15, &path);
        tracker.on_position(100.0, true, &path);
        listen(&mut tracker, 101, 115, &path);
        assert_eq!(tracker.accumulated_secs, 30.0);
        assert_eq!(load_store(&path).unwrap().total_seconds, 30.0);
        tracker.on_position(50.0, true, &path);
        listen(&mut tracker, 51, 56, &path);
        tracker.on_finished(&path);
        assert_eq!(load_store(&path).unwrap().total_seconds, 36.0);
        assert_eq!(load_store(&path).unwrap().total_plays, 1);
    }

    #[test]
    fn invalid_positions_are_ignored_and_jump_boundary_is_inclusive() {
        let dir = TestDir::new();
        let path = dir.path();
        let mut tracker = ActivePlayTracker::new();
        tracker.start_track(&track("Positions", "Artist", 200), &path);
        tracker.on_position(10.0, true, &path);
        for pos in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for playing in [false, true] {
                tracker.on_position(pos, playing, &path);
                assert_eq!(tracker.last_pos, Some(10.0));
            }
        }
        tracker.on_position(10.0, true, &path);
        tracker.on_position(12.5, true, &path);
        assert_eq!(tracker.accumulated_secs, 2.5);
        tracker.on_position(15.25, true, &path);
        assert_eq!(tracker.accumulated_secs, 2.5);
        tracker.on_position(16.25, true, &path);
        assert_eq!(tracker.accumulated_secs, 3.5);
        assert!(!path.exists());
    }

    #[test]
    fn repeated_flushes_preserve_fractional_seconds_without_recounting() {
        let dir = TestDir::new();
        let path = dir.path();
        let mut tracker = ActivePlayTracker::new();
        tracker.start_track(&track("Fractional", "Artist", 200), &path);
        listen(&mut tracker, 0, 30, &path);
        for pos in [30.25, 30.5, 30.75, 31.0] {
            tracker.on_position(pos, true, &path);
            tracker.flush_remaining(&path);
            tracker.flush_remaining(&path);
            assert_eq!(tracker.queued_secs, pos);
            let store = load_store(&path).unwrap();
            assert_eq!(store.total_plays, 1);
            assert_eq!(store.total_seconds, pos);
            assert_eq!(store.tracks["Fractional"].total_seconds, pos);
            assert_eq!(store.artists["Artist"].total_seconds, pos);
        }
        tracker.on_finished(&path);
        assert_eq!(load_wrapped_summary(&path).top_tracks[0].total_seconds, 31);
        assert_idle(&tracker);
    }

    #[test]
    fn starting_next_track_flushes_previous_and_resets_active_metadata() {
        let dir = TestDir::new();
        let path = dir.path();
        let mut tracker = ActivePlayTracker::new();
        let first = track("First", "First Artist", 200);
        tracker.start_track(&first, &path);
        assert_eq!(tracker.track_key, first.id);
        listen(&mut tracker, 0, 35, &path);
        let second = Track {
            title: "Local Song".into(),
            artist: "Second Artist".into(),
            url: "/music/song.ogg".into(),
            source: "Local".into(),
            duration: -10,
            ..Track::default()
        };
        tracker.start_track(&second, &path);
        let store = load_store(&path).unwrap();
        assert_eq!(store.total_plays, 1);
        assert_eq!(store.total_seconds, 35.0);
        assert_eq!(store.tracks["First"].total_seconds, 35.0);
        assert_eq!(store.artists["First Artist"].total_seconds, 35.0);
        assert_eq!(tracker.track_key, second.url);
        assert_eq!(tracker.title, second.title);
        assert_eq!(tracker.artist, second.artist);
        assert_eq!(tracker.source, second.source);
        assert_eq!(tracker.duration_secs, 0.0);
        assert_eq!(tracker.last_pos, None);
        assert_eq!(tracker.accumulated_secs, 0.0);
        assert_eq!(tracker.queued_secs, 0.0);
        assert!(!tracker.counted);
        listen(&mut tracker, 0, 30, &path);
        tracker.on_finished(&path);
        let store = load_store(&path).unwrap();
        assert_eq!(store.total_plays, 2);
        assert_eq!(store.total_seconds, 65.0);
        assert_eq!(store.tracks[&second.url].source, "Local");
        assert_eq!(store.tracks[&second.url].title, "Local Song");
        assert_idle(&tracker);
    }

    #[test]
    fn aggregates_artists_and_ignores_blank_and_unknown_names() {
        let dir = TestDir::new();
        let path = dir.path();
        let mut tracker = ActivePlayTracker::new();
        play(&mut tracker, &track("One", "Artist", 200), 30, &path);
        play(&mut tracker, &track("Two", " Artist ", 200), 40, &path);
        play(&mut tracker, &track("One", "Artist", 200), 35, &path);
        for (index, artist) in [
            "",
            " \t ",
            "Unknown Artist",
            "uNkNoWn ArTiSt",
            " Unknown Artist ",
        ]
        .into_iter()
        .enumerate()
        {
            play(
                &mut tracker,
                &track(&format!("Unknown {index}"), artist, 200),
                30,
                &path,
            );
        }
        let summary = load_wrapped_summary(&path);
        assert_eq!(summary.total_plays, 8);
        assert_eq!(summary.total_minutes, 4);
        assert_eq!(summary.formatted_time, "4m");
        assert_eq!(summary.top_tracks.len(), 7);
        assert_eq!(summary.top_tracks[0].title, "One");
        assert_eq!(summary.top_tracks[0].plays, 2);
        assert_eq!(summary.top_tracks[0].total_seconds, 65);
        assert_eq!(summary.top_artists.len(), 1);
        assert_eq!(summary.top_artists[0].name, "Artist");
        assert_eq!(summary.top_artists[0].plays, 3);
        assert_eq!(summary.top_artists[0].total_seconds, 105);
        assert_eq!(load_store(&path).unwrap().artists.len(), 1);

        // Filtering also applies to existing JSON, before selecting the top ten.
        let mut store = load_store(&path).unwrap();
        for name in ["", " \t", " UNKNOWN ARTIST "] {
            store.artists.insert(
                name.into(),
                ArtistStats {
                    plays: 100,
                    total_seconds: 3000.0,
                },
            );
        }
        write_store(&path, &store).unwrap();
        assert_eq!(load_wrapped_summary(&path), summary);
    }

    #[test]
    fn top_ten_sort_by_plays_then_seconds_then_title_or_name() {
        let dir = TestDir::new();
        let path = dir.path();
        let mut store = StatsStore {
            total_plays: 14,
            total_seconds: 2160.0,
            ..StatsStore::default()
        };
        for index in 0..13 {
            let plays = if index == 0 { 2 } else { 1 };
            let seconds = f64::from(index / 2) * 60.0;
            store.tracks.insert(
                format!("key-{index}"),
                TrackStats {
                    title: format!("Track {index:02}"),
                    plays,
                    total_seconds: seconds,
                    ..TrackStats::default()
                },
            );
            store.artists.insert(
                format!("Artist {index:02}"),
                ArtistStats {
                    plays,
                    total_seconds: seconds,
                },
            );
        }
        write_store(&path, &store).unwrap();
        let summary = load_wrapped_summary(&path);
        let order = [0, 12, 10, 11, 8, 9, 6, 7, 4, 5];
        assert_eq!(summary.top_tracks.len(), 10);
        assert_eq!(summary.top_artists.len(), 10);
        for (rank, index) in order.into_iter().enumerate() {
            assert_eq!(summary.top_tracks[rank].title, format!("Track {index:02}"));
            assert_eq!(summary.top_artists[rank].name, format!("Artist {index:02}"));
        }
        assert_eq!(summary.total_plays, 14);
        assert_eq!(summary.total_minutes, 36);
    }

    #[test]
    fn rtl_flags_use_title_and_artist_direction_independently() {
        let dir = TestDir::new();
        let path = dir.path();
        let mut tracker = ActivePlayTracker::new();
        for (id, title, artist, rtl_title, rtl_artist) in [
            ("hebrew", "🔥 שיר", "עומר אדם", true, true),
            ("arabic", "مرحبا", "فنان", true, true),
            ("mixed", "English שיר", "Latin فنان", false, false),
            ("neutral", "123 !!!", "עומר אדם", false, true),
        ] {
            let mut song = track(id, artist, 200);
            song.title = title.into();
            play(&mut tracker, &song, 30, &path);
            let summary = load_wrapped_summary(&path);
            let track = summary
                .top_tracks
                .iter()
                .find(|t| t.title == title)
                .unwrap();
            let artist = summary
                .top_artists
                .iter()
                .find(|a| a.name == artist)
                .unwrap();
            assert_eq!(track.is_rtl, rtl_title);
            assert_eq!(artist.is_rtl, rtl_artist);
        }
    }

    #[test]
    fn missing_empty_and_corrupt_json_load_as_empty_without_rewriting() {
        let dir = TestDir::new();
        let path = dir.path();
        assert_empty(&path);
        assert!(!path.exists());
        for data in [
            "",
            " \n ",
            "{bad json",
            "null",
            "[]",
            "{}",
            r#"{"tracks":false}"#,
            r#"{"total_plays":"bad"}"#,
        ] {
            fs::write(&path, data).unwrap();
            assert_empty(&path);
            assert_eq!(fs::read_to_string(&path).unwrap(), data);
        }
        assert_empty(&dir.0);
    }

    #[test]
    fn corrupt_history_is_preserved_and_deltas_are_retried_once() {
        let dir = TestDir::new();
        let path = dir.path();
        for invalid in ["[]", "{}", r#"{"other":42}"#] {
            fs::write(&path, invalid).unwrap();
            assert_eq!(
                load_store(&path).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        fs::write(&path, "{broken JSON").unwrap();
        let mut tracker = ActivePlayTracker::new();
        play(&mut tracker, &track("Recovered", "Artist", 200), 35, &path);
        assert_eq!(fs::read(&path).unwrap(), b"{broken JSON");
        fs::write(&path, r#"{"total_plays":5,"total_seconds":100}"#).unwrap();
        tracker.flush_remaining(&path);
        tracker.flush_remaining(&path);
        let store = load_store(&path).unwrap();
        assert_eq!(store.total_plays, 6);
        assert_eq!(store.total_seconds, 135.0);
        assert_eq!(store.tracks.len(), 1);
        assert_eq!(store.artists.len(), 1);
    }

    #[test]
    fn read_and_write_failures_retain_pending_counts_across_tracks() {
        let dir = TestDir::new();
        let path = dir.path();
        let mut tracker = ActivePlayTracker::new();
        fs::create_dir(&path).unwrap();
        play(&mut tracker, &track("First", "Artist", 40), 21, &path);
        fs::remove_dir(&path).unwrap();
        let temp = dir
            .0
            .join(format!(".stats.json.tmp.{}", std::process::id()));
        fs::create_dir(&temp).unwrap();
        play(&mut tracker, &track("Next", "Artist", 200), 35, &path);
        assert!(!path.exists());
        fs::remove_dir(&temp).unwrap();
        tracker.flush_remaining(&path);
        tracker.flush_remaining(&path);
        let store = load_store(&path).unwrap();
        assert_eq!(store.total_plays, 2);
        assert_eq!(store.total_seconds, 56.0);
        assert_eq!(store.tracks["First"].total_seconds, 21.0);
        assert_eq!(store.tracks["Next"].total_seconds, 35.0);
        assert_eq!(store.artists["Artist"].plays, 2);
    }

    #[test]
    fn reset_creates_parents_and_atomically_replaces_existing_history() {
        let dir = TestDir::new();
        let path = dir.0.join("nested/config/stats.json");
        reset_stats(&path).unwrap();
        assert!(path.is_file());
        assert_empty(&path);
        let mut tracker = ActivePlayTracker::new();
        play(
            &mut tracker,
            &track("Before Reset", "Artist", 200),
            60,
            &path,
        );
        let before = fs::read(&path).unwrap();
        assert!(!before.is_empty());
        #[cfg(unix)]
        let mut old_file = fs::File::open(&path).unwrap();

        reset_stats(&path).unwrap();
        assert_empty(&path);
        let store: StatsStore = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(store.total_seconds, 0.0);
        assert!(store.tracks.is_empty());
        assert!(store.artists.is_empty());
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::io::Read;
            let mut old_bytes = Vec::new();
            old_file.read_to_end(&mut old_bytes).unwrap();
            assert_eq!(old_bytes, before);
        }
        reset_stats(&path).unwrap();
        assert_empty(&path);
    }

    #[test]
    fn failed_rename_preserves_destination_and_removes_temp_file() {
        let dir = TestDir::new();
        let path = dir.path();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("keep"), "untouched").unwrap();
        assert!(reset_stats(&path).is_err());
        assert_eq!(fs::read_to_string(path.join("keep")).unwrap(), "untouched");
        assert!(!dir
            .0
            .join(format!(".stats.json.tmp.{}", std::process::id()))
            .exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_write_preserves_history_and_removes_temp_file() {
        use std::os::unix::fs::symlink;

        let dir = TestDir::new();
        let path = dir.path();
        let mut tracker = ActivePlayTracker::new();
        play(&mut tracker, &track("Preserved", "Artist", 200), 30, &path);
        let before = fs::read(&path).unwrap();
        let temp = dir
            .0
            .join(format!(".stats.json.tmp.{}", std::process::id()));
        symlink("/dev/full", &temp).unwrap();
        assert!(reset_stats(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(fs::symlink_metadata(temp).is_err());
    }

    #[test]
    fn concurrent_trackers_do_not_lose_plays_or_seconds() {
        let dir = TestDir::new();
        let path = dir.path();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut tracker = ActivePlayTracker::new();
                    play(&mut tracker, &track("Shared", "Artist", 200), 35, &path);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let store = load_store(&path).unwrap();
        assert_eq!(store.total_plays, 8);
        assert_eq!(store.total_seconds, 280.0);
        assert_eq!(store.tracks["Shared"].plays, 8);
        assert_eq!(store.tracks["Shared"].total_seconds, 280.0);
        assert_eq!(store.artists["Artist"].plays, 8);
        assert_eq!(store.artists["Artist"].total_seconds, 280.0);
    }

    #[test]
    fn listening_time_formats_minutes_and_unbounded_hours() {
        for (seconds, expected) in [
            (0, "0m"),
            (59, "0m"),
            (60, "1m"),
            (42 * 60 + 59, "42m"),
            (3599, "59m"),
            (3600, "1h 0m"),
            (14 * 3600 + 32 * 60, "14h 32m"),
            (49 * 3600 + 3 * 60 + 59, "49h 3m"),
            (u64::MAX, "5124095576030431h 0m"),
        ] {
            assert_eq!(format_listening_time(seconds), expected);
        }
    }
}
