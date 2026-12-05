use serde::{Deserialize, Serialize};

pub(crate) fn hide_window(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(cmd, 0x08000000); // CREATE_NO_WINDOW
    #[cfg(not(windows))]
    let _ = cmd;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SourceMode {
    YouTube = 0,
    SoundCloud = 1,
    Local = 2,
    Favorites = 3,
    Playlists = 4,
}

impl SourceMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SourceMode::YouTube => "YouTube",
            SourceMode::SoundCloud => "SoundCloud",
            SourceMode::Local => "Local",
            SourceMode::Favorites => "Favorites",
            SourceMode::Playlists => "Playlists",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        if s.eq_ignore_ascii_case("SoundCloud") {
            SourceMode::SoundCloud
        } else if s.eq_ignore_ascii_case("Local") {
            SourceMode::Local
        } else if s.eq_ignore_ascii_case("Favorites") {
            SourceMode::Favorites
        } else if s.eq_ignore_ascii_case("Playlists") {
            SourceMode::Playlists
        } else {
            SourceMode::YouTube
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatMode {
    Off = 0,
    All = 1,
    One = 2,
}

impl RepeatMode {
    pub fn next(self) -> Self {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RepeatMode::Off => "Off",
            RepeatMode::All => "All",
            RepeatMode::One => "1",
        }
    }

    pub fn next_index_on_finish(self, current: Option<usize>, queue_len: usize) -> Option<usize> {
        if queue_len == 0 {
            return None;
        }
        let cur = current.unwrap_or(0);
        match self {
            RepeatMode::One => Some(cur.min(queue_len - 1)),
            RepeatMode::All => Some((cur + 1) % queue_len),
            RepeatMode::Off => (cur + 1 < queue_len).then_some(cur + 1),
        }
    }
}

pub fn manual_next_index(current: Option<usize>, queue_len: usize) -> Option<usize> {
    (queue_len > 0).then(|| (current.unwrap_or(0) + 1) % queue_len)
}

pub fn manual_prev_index(current: Option<usize>, queue_len: usize) -> Option<usize> {
    (queue_len > 0).then(|| (current.unwrap_or(0) + queue_len - 1) % queue_len)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Track {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, alias = "artUrl")]
    pub art_url: String,
    #[serde(default)]
    pub duration: i32,
    #[serde(default)]
    pub source: String,
}

impl Track {
    pub fn identity_eq(&self, other: &Track) -> bool {
        if !self.id.is_empty() && !other.id.is_empty() {
            return self.id == other.id;
        }
        if !self.url.is_empty() && !other.url.is_empty() {
            return self.url == other.url;
        }
        false
    }

    #[allow(dead_code)]
    pub fn key(&self) -> String {
        if !self.id.is_empty() {
            format!("{}:{}", self.source, self.id)
        } else {
            format!("{}:{}", self.source, self.url)
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Playlist {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub tracks: Vec<Track>,
}

pub fn format_duration(total_seconds: i32) -> String {
    let s = total_seconds.max(0);
    format!("{}:{:02}", s / 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hide_window_preserves_command_settings() {
        let mut cmd = std::process::Command::new("yt-dlp");
        cmd.args(["--no-playlist", "https://example.test/song"])
            .env("PYTHONUNBUFFERED", "1");
        hide_window(&mut cmd);
        assert_eq!(cmd.get_program(), "yt-dlp");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            ["--no-playlist", "https://example.test/song"]
        );
        assert_eq!(
            cmd.get_envs().collect::<Vec<_>>(),
            [(
                std::ffi::OsStr::new("PYTHONUNBUFFERED"),
                Some(std::ffi::OsStr::new("1"))
            )]
        );
    }

    #[test]
    fn repeat_mode_cycles() {
        assert_eq!(RepeatMode::Off.next(), RepeatMode::All);
        assert_eq!(RepeatMode::All.next(), RepeatMode::One);
        assert_eq!(RepeatMode::One.next(), RepeatMode::Off);
    }

    #[test]
    fn one_replays_same_index() {
        assert_eq!(RepeatMode::One.next_index_on_finish(Some(1), 3), Some(1));
        assert_eq!(RepeatMode::One.next_index_on_finish(None, 3), Some(0));
    }

    #[test]
    fn all_wraps_around() {
        assert_eq!(RepeatMode::All.next_index_on_finish(Some(2), 3), Some(0));
        assert_eq!(RepeatMode::All.next_index_on_finish(Some(0), 1), Some(0));
    }

    #[test]
    fn off_stops_at_end() {
        assert_eq!(RepeatMode::Off.next_index_on_finish(Some(2), 3), None);
        assert_eq!(RepeatMode::Off.next_index_on_finish(Some(1), 3), Some(2));
        assert_eq!(RepeatMode::Off.next_index_on_finish(Some(0), 0), None);
    }

    #[test]
    fn manual_navigation_ignores_repeat_mode() {
        assert_eq!(manual_next_index(Some(2), 3), Some(0));
        assert_eq!(manual_prev_index(Some(0), 3), Some(2));
        assert_eq!(manual_next_index(None, 0), None);
        assert_eq!(manual_prev_index(None, 0), None);
    }
}
