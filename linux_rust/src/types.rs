use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn trim_allocator() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::malloc_trim(0);
    }
    #[cfg(not(target_os = "linux"))]
    {}
}

pub(crate) fn hide_window(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(cmd, 0x08000000); // CREATE_NO_WINDOW
    #[cfg(not(windows))]
    let _ = cmd;
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn create_window_ex_w(
    ex: u32,
    class: *const u16,
    title: *const u16,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: isize,
    menu: isize,
    instance: isize,
    param: *mut std::ffi::c_void,
) -> isize {
    #[link(name = "user32")]
    extern "system" {
        fn CreateWindowExW(
            ex: u32,
            class: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: isize,
            menu: isize,
            instance: isize,
            param: *mut std::ffi::c_void,
        ) -> isize;
    }
    CreateWindowExW(
        ex, class, title, style, x, y, width, height, parent, menu, instance, param,
    )
}

#[cfg(windows)]
pub(crate) unsafe fn destroy_window(hwnd: isize) -> i32 {
    #[link(name = "user32")]
    extern "system" {
        fn DestroyWindow(hwnd: isize) -> i32;
    }
    DestroyWindow(hwnd)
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

static SHUFFLE_SEED_COUNTER: AtomicU64 = AtomicU64::new(1);

fn splitmix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn next_shuffle_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    splitmix64(
        nanos as u64
            ^ (nanos >> 64) as u64
            ^ (u64::from(std::process::id()) << 32)
            ^ SHUFFLE_SEED_COUNTER.fetch_add(1, Ordering::Relaxed),
    )
}

struct Rng64(u64);

impl Rng64 {
    fn gen_range(&mut self, bound: usize) -> usize {
        assert!(bound > 0);
        let bound = bound as u64;
        // Reject the short remainder of the u64 range to avoid modulo bias.
        let threshold = bound.wrapping_neg() % bound;
        loop {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let value = splitmix64(self.0);
            if value >= threshold {
                return (value % bound) as usize;
            }
        }
    }
}

fn fisher_yates_shuffle(slice: &mut [usize], rng: &mut Rng64) {
    for i in (1..slice.len()).rev() {
        slice.swap(i, rng.gen_range(i + 1));
    }
}

#[derive(Debug, Default, Clone)]
pub struct ShuffleState {
    pub enabled: bool,
    pub order: Vec<usize>,
    pub pos: usize,
}

impl ShuffleState {
    fn valid_order(&self, queue_len: usize) -> bool {
        if self.order.len() != queue_len {
            return false;
        }
        let mut seen = vec![false; queue_len];
        self.order
            .iter()
            .all(|&idx| idx < queue_len && !std::mem::replace(&mut seen[idx], true))
    }

    fn ensure_order_with_seed(&mut self, queue_len: usize, current: Option<usize>, seed: u64) {
        if !self.valid_order(queue_len)
            || (queue_len > 0 && self.pos >= queue_len)
            || current.is_some_and(|idx| self.order.get(self.pos) != Some(&idx))
        {
            self.rebuild_with_seed(queue_len, current, seed);
        }
    }

    pub fn rebuild(&mut self, queue_len: usize, anchor: Option<usize>) {
        self.rebuild_with_seed(queue_len, anchor, next_shuffle_seed());
    }

    pub fn rebuild_with_seed(&mut self, queue_len: usize, anchor: Option<usize>, seed: u64) {
        self.order = (0..queue_len).collect();
        self.pos = 0;
        let mut rng = Rng64(seed);
        if let Some(idx) = anchor.filter(|&idx| idx < queue_len) {
            self.order.swap(0, idx);
            fisher_yates_shuffle(&mut self.order[1..], &mut rng);
        } else {
            fisher_yates_shuffle(&mut self.order, &mut rng);
        }
    }

    fn reshuffle_next_cycle_with_seed(
        &mut self,
        queue_len: usize,
        last_played: Option<usize>,
        seed: u64,
    ) {
        self.order = (0..queue_len).collect();
        self.pos = 0;
        let mut rng = Rng64(seed);
        fisher_yates_shuffle(&mut self.order, &mut rng);
        if queue_len > 1 && last_played == self.order.first().copied() {
            self.order.swap(0, 1 + rng.gen_range(queue_len - 1));
        }
    }

    pub fn toggle(&mut self, queue_len: usize, current: Option<usize>) -> bool {
        self.enabled = !self.enabled;
        self.sync_replaced(queue_len, current);
        self.enabled
    }

    pub fn start_shuffled(&mut self, queue_len: usize) -> Option<usize> {
        self.enabled = true;
        self.rebuild(queue_len, None);
        self.order.first().copied()
    }

    pub fn on_user_select(&mut self, idx: usize, queue_len: usize) {
        if self.enabled {
            self.rebuild(queue_len, Some(idx));
        }
    }

    pub fn sync_replaced(&mut self, queue_len: usize, current: Option<usize>) {
        if self.enabled {
            self.rebuild(queue_len, current);
        } else {
            self.order.clear();
            self.pos = 0;
        }
    }

    pub fn sync_appended(&mut self, new_len: usize, current: Option<usize>) {
        if !self.enabled {
            return;
        }
        let old_len = self.order.len();
        if old_len < new_len && self.valid_order(old_len) && (old_len == 0 || self.pos < old_len) {
            self.order.extend(old_len..new_len);
            let start = self.pos.saturating_add(1).min(new_len);
            fisher_yates_shuffle(&mut self.order[start..], &mut Rng64(next_shuffle_seed()));
        } else {
            self.rebuild(new_len, current);
        }
    }

    pub fn sync_removed(&mut self, removed_idx: usize, new_len: usize, current: Option<usize>) {
        if !self.enabled {
            return;
        }
        if let Some(removed_pos) = self.order.iter().position(|&idx| idx == removed_idx) {
            self.order.remove(removed_pos);
            if removed_pos < self.pos {
                self.pos -= 1;
            }
        }
        for idx in &mut self.order {
            if *idx > removed_idx {
                *idx -= 1;
            }
        }
        self.pos = current
            .and_then(|idx| self.order.iter().position(|&item| item == idx))
            .unwrap_or_else(|| self.pos.min(self.order.len().saturating_sub(1)));
        if !self.valid_order(new_len) {
            self.rebuild(new_len, current);
        }
    }

    pub fn current_or_first(&mut self, queue_len: usize) -> Option<usize> {
        if !self.enabled {
            return None;
        }
        self.ensure_order_with_seed(queue_len, None, next_shuffle_seed());
        self.order.get(self.pos).copied()
    }

    pub fn on_track_finished(
        &mut self,
        repeat_mode: RepeatMode,
        current: Option<usize>,
        queue_len: usize,
    ) -> Option<usize> {
        self.on_track_finished_with_seed(repeat_mode, current, queue_len, next_shuffle_seed())
    }

    /// Non-mutating peek at the next index when the current track finishes.
    pub fn peek_next_on_finish(
        &self,
        repeat_mode: RepeatMode,
        current: Option<usize>,
        queue_len: usize,
    ) -> Option<usize> {
        if !self.enabled {
            return repeat_mode.next_index_on_finish(current, queue_len);
        }
        if queue_len == 0 {
            return None;
        }
        if repeat_mode == RepeatMode::One {
            return Some(current.unwrap_or(0).min(queue_len - 1));
        }
        if self.valid_order(queue_len)
            && self.pos < queue_len
            && current.is_none_or(|idx| self.order.get(self.pos) == Some(&idx))
        {
            if self.pos + 1 < self.order.len() {
                return Some(self.order[self.pos + 1]);
            }
            return None;
        }
        None
    }

    pub fn on_track_finished_with_seed(
        &mut self,
        repeat_mode: RepeatMode,
        current: Option<usize>,
        queue_len: usize,
        seed: u64,
    ) -> Option<usize> {
        if !self.enabled {
            return repeat_mode.next_index_on_finish(current, queue_len);
        }
        if queue_len == 0 {
            return None;
        }
        if repeat_mode == RepeatMode::One {
            return Some(current.unwrap_or(0).min(queue_len - 1));
        }
        self.ensure_order_with_seed(queue_len, current, seed);
        if self.pos + 1 < self.order.len() {
            self.pos += 1;
            Some(self.order[self.pos])
        } else if repeat_mode == RepeatMode::All {
            let last = self.order.get(self.pos).copied().or(current);
            self.reshuffle_next_cycle_with_seed(queue_len, last, seed);
            self.order.first().copied()
        } else {
            None
        }
    }

    pub fn manual_next(&mut self, current: Option<usize>, queue_len: usize) -> Option<usize> {
        self.manual_next_with_seed(current, queue_len, next_shuffle_seed())
    }

    pub fn manual_next_with_seed(
        &mut self,
        current: Option<usize>,
        queue_len: usize,
        seed: u64,
    ) -> Option<usize> {
        if !self.enabled {
            return manual_next_index(current, queue_len);
        }
        if queue_len == 0 {
            return None;
        }
        self.ensure_order_with_seed(queue_len, current, seed);
        if self.pos + 1 < self.order.len() {
            self.pos += 1;
            Some(self.order[self.pos])
        } else {
            let last = self.order.get(self.pos).copied().or(current);
            self.reshuffle_next_cycle_with_seed(queue_len, last, seed);
            self.order.first().copied()
        }
    }

    pub fn manual_prev(&mut self, current: Option<usize>, queue_len: usize) -> Option<usize> {
        if !self.enabled {
            return manual_prev_index(current, queue_len);
        }
        if queue_len == 0 {
            return None;
        }
        self.ensure_order_with_seed(queue_len, current, next_shuffle_seed());
        self.pos = if self.pos > 0 {
            self.pos - 1
        } else {
            self.order.len() - 1
        };
        Some(self.order[self.pos])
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_url: Option<String>,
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

/// Ephemeral "Play Next / Up-Next" queue that plays ahead of the active list
/// without mutating saved playlists.
#[derive(Debug, Clone, Default)]
pub struct UpNextQueue {
    tracks: Vec<Track>,
}

impl UpNextQueue {
    pub fn new() -> Self {
        Self { tracks: Vec::new() }
    }

    pub fn push_back(&mut self, track: Track) {
        self.tracks.push(track);
    }

    #[allow(dead_code)]
    pub fn play_next(&mut self, track: Track) {
        self.tracks.insert(0, track);
    }

    pub fn pop_front(&mut self) -> Option<Track> {
        if self.tracks.is_empty() {
            None
        } else {
            Some(self.tracks.remove(0))
        }
    }

    pub fn remove(&mut self, idx: usize) -> Option<Track> {
        (idx < self.tracks.len()).then(|| self.tracks.remove(idx))
    }

    pub fn move_up(&mut self, idx: usize) -> bool {
        if idx == 0 || idx >= self.tracks.len() {
            return false;
        }
        self.tracks.swap(idx - 1, idx);
        true
    }

    pub fn move_down(&mut self, idx: usize) -> bool {
        if idx + 1 >= self.tracks.len() {
            return false;
        }
        self.tracks.swap(idx, idx + 1);
        true
    }

    pub fn clear(&mut self) {
        self.tracks.clear();
        self.tracks.shrink_to_fit();
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    #[allow(dead_code)]
    pub fn peek_front(&self) -> Option<&Track> {
        self.tracks.first()
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    pub fn tracks_mut(&mut self) -> &mut [Track] {
        &mut self.tracks
    }

    pub fn remove_local_path(&mut self, path: &str) {
        self.tracks.retain(|t| t.url != path && t.id != path);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaylistSortMode {
    #[default]
    Added = 0,
    Title = 1,
    Artist = 2,
    Duration = 3,
}

impl PlaylistSortMode {
    pub fn next(self) -> Self {
        match self {
            Self::Added => Self::Title,
            Self::Title => Self::Artist,
            Self::Artist => Self::Duration,
            Self::Duration => Self::Added,
        }
    }

    #[allow(dead_code)]
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::Title,
            2 => Self::Artist,
            3 => Self::Duration,
            _ => Self::Added,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Added => "Order",
            Self::Title => "Title",
            Self::Artist => "Artist",
            Self::Duration => "Time",
        }
    }
}

pub fn sort_tracks(tracks: &[Track], mode: PlaylistSortMode) -> Vec<Track> {
    let mut out = tracks.to_vec();
    match mode {
        PlaylistSortMode::Added => {}
        PlaylistSortMode::Title => {
            out.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
        }
        PlaylistSortMode::Artist => {
            out.sort_by(|a, b| {
                a.artist
                    .to_lowercase()
                    .cmp(&b.artist.to_lowercase())
                    .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
            });
        }
        PlaylistSortMode::Duration => {
            out.sort_by(|a, b| {
                a.duration
                    .cmp(&b.duration)
                    .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
            });
        }
    }
    out
}

/// Case-insensitive Unicode-safe filter (handles ASCII and Hebrew/RTL text).
pub fn matches_filter(haystack: &str, query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return true;
    }
    if haystack.is_ascii() && q.is_ascii() {
        let q_bytes = q.as_bytes();
        haystack
            .as_bytes()
            .windows(q_bytes.len())
            .any(|w| w.eq_ignore_ascii_case(q_bytes))
    } else {
        haystack.to_lowercase().contains(&q.to_lowercase())
    }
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

    fn seeded_shuffle(queue_len: usize, anchor: Option<usize>, seed: u64) -> ShuffleState {
        let mut shuffle = ShuffleState {
            enabled: true,
            ..ShuffleState::default()
        };
        shuffle.rebuild_with_seed(queue_len, anchor, seed);
        shuffle
    }

    fn assert_permutation(order: &[usize], queue_len: usize) {
        let mut sorted = order.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..queue_len).collect::<Vec<_>>());
    }

    #[test]
    fn shuffle_rng_is_deterministic_and_bounded() {
        assert_eq!(splitmix64(0x9E37_79B9_7F4A_7C15), 0xE220_A839_7B1D_CDAF);
        for bound in [1, 2, 3, 17, usize::MAX / 2 + 2, usize::MAX] {
            let mut a = Rng64(0);
            let mut b = Rng64(0);
            for _ in 0..128 {
                let value = a.gen_range(bound);
                assert!(value < bound);
                assert_eq!(value, b.gen_range(bound));
            }
        }
        assert_eq!(
            seeded_shuffle(20, None, 42).order,
            seeded_shuffle(20, None, 42).order
        );
        assert_ne!(
            seeded_shuffle(20, None, 42).order,
            seeded_shuffle(20, None, 43).order
        );
    }

    #[test]
    fn shuffle_visits_every_index_once_per_cycle() {
        for queue_len in 1..24 {
            for seed in 0..32 {
                let mut shuffle = seeded_shuffle(queue_len, Some(queue_len / 2), seed);
                let mut current = shuffle.current_or_first(queue_len).unwrap();
                for cycle in 0..3 {
                    let mut visited = vec![current];
                    for _ in 1..queue_len {
                        current = shuffle
                            .on_track_finished_with_seed(
                                RepeatMode::All,
                                Some(current),
                                queue_len,
                                seed + cycle,
                            )
                            .unwrap();
                        visited.push(current);
                    }
                    assert_permutation(&visited, queue_len);
                    let last = current;
                    current = shuffle
                        .on_track_finished_with_seed(
                            RepeatMode::All,
                            Some(current),
                            queue_len,
                            seed + cycle,
                        )
                        .unwrap();
                    if queue_len > 1 {
                        assert_ne!(current, last);
                    }
                }
            }
        }
    }

    #[test]
    fn shuffle_user_selection_anchors_without_duplicates() {
        for queue_len in 1..16 {
            let mut shuffle = seeded_shuffle(queue_len, None, 7);
            for idx in 0..queue_len {
                shuffle.on_user_select(idx, queue_len);
                assert_eq!(shuffle.pos, 0);
                assert_eq!(shuffle.order[0], idx);
                assert_permutation(&shuffle.order, queue_len);
            }
            shuffle.rebuild_with_seed(queue_len, Some(queue_len), 7);
            assert_permutation(&shuffle.order, queue_len);
        }
    }

    #[test]
    fn shuffle_manual_navigation_retraces_history() {
        let mut shuffle = seeded_shuffle(8, Some(3), 17);
        let order = shuffle.order.clone();
        for idx in 1..order.len() {
            assert_eq!(
                shuffle.manual_next(Some(order[idx - 1]), 8),
                Some(order[idx])
            );
        }
        for idx in (0..order.len() - 1).rev() {
            assert_eq!(
                shuffle.manual_prev(Some(order[idx + 1]), 8),
                Some(order[idx])
            );
        }
        assert_eq!(shuffle.manual_next(Some(order[0]), 8), Some(order[1]));
        assert_eq!(shuffle.manual_prev(Some(order[1]), 8), Some(order[0]));
        assert_eq!(
            shuffle.manual_prev(Some(order[0]), 8),
            order.last().copied()
        );
        assert_eq!(shuffle.order, order);
    }

    #[test]
    fn shuffle_new_cycles_avoid_back_to_back_repeats_across_seeds() {
        for queue_len in 2..16 {
            for seed in 0..256 {
                let mut shuffle = seeded_shuffle(queue_len, None, seed);
                // Force the next seeded cycle to start with the previous last track.
                shuffle.order.swap(0, queue_len - 1);
                shuffle.pos = queue_len - 1;
                let last = shuffle.order[shuffle.pos];
                let mut manual = shuffle.clone();
                let next = shuffle
                    .on_track_finished_with_seed(RepeatMode::All, Some(last), queue_len, seed)
                    .unwrap();
                assert_ne!(next, last);
                assert_eq!(shuffle.pos, 0);
                assert_permutation(&shuffle.order, queue_len);
                assert_eq!(
                    manual.manual_next_with_seed(Some(last), queue_len, seed),
                    Some(next)
                );
                assert_eq!(manual.order, shuffle.order);
            }
        }
    }

    #[test]
    fn shuffle_repeat_one_replays_without_advancing() {
        let mut shuffle = seeded_shuffle(7, None, 42);
        shuffle.pos = 3;
        let order = shuffle.order.clone();
        let current = order[shuffle.pos];
        for seed in 0..32 {
            assert_eq!(
                shuffle.on_track_finished_with_seed(RepeatMode::One, Some(current), 7, seed,),
                Some(current)
            );
            assert_eq!(shuffle.pos, 3);
            assert_eq!(shuffle.order, order);
        }
        assert_eq!(shuffle.on_track_finished(RepeatMode::One, None, 7), Some(0));
        assert_eq!(
            shuffle.on_track_finished(RepeatMode::One, Some(99), 7),
            Some(6)
        );
    }

    #[test]
    fn shuffle_repeat_off_stops_after_one_cycle() {
        for seed in 0..64 {
            let mut shuffle = seeded_shuffle(12, Some(5), seed);
            let order = shuffle.order.clone();
            for pos in 0..order.len() {
                assert_eq!(
                    shuffle.on_track_finished_with_seed(
                        RepeatMode::Off,
                        Some(order[pos]),
                        12,
                        seed,
                    ),
                    order.get(pos + 1).copied()
                );
            }
            assert_eq!(shuffle.pos, 11);
            assert_eq!(shuffle.order, order);
        }
    }

    #[test]
    fn shuffle_empty_and_single_track_queues() {
        let mut shuffle = ShuffleState::default();
        assert_eq!(shuffle.start_shuffled(0), None);
        assert!(shuffle.enabled);
        assert_eq!(shuffle.current_or_first(0), None);
        for mode in [RepeatMode::Off, RepeatMode::All, RepeatMode::One] {
            assert_eq!(shuffle.on_track_finished(mode, None, 0), None);
        }
        assert_eq!(shuffle.manual_next(None, 0), None);
        assert_eq!(shuffle.manual_prev(None, 0), None);
        assert_eq!(shuffle.start_shuffled(1), Some(0));
        assert_eq!(shuffle.current_or_first(1), Some(0));
        assert_eq!(shuffle.manual_next(Some(0), 1), Some(0));
        assert_eq!(shuffle.manual_prev(Some(0), 1), Some(0));
        assert_eq!(
            shuffle.on_track_finished(RepeatMode::All, Some(0), 1),
            Some(0)
        );
        assert_eq!(
            shuffle.on_track_finished(RepeatMode::One, Some(0), 1),
            Some(0)
        );
        assert_eq!(shuffle.on_track_finished(RepeatMode::Off, Some(0), 1), None);
    }

    #[test]
    fn shuffle_disabled_preserves_sequential_navigation_and_repeat() {
        let mut shuffle = ShuffleState::default();
        for queue_len in 0_usize..8 {
            for current in [None, Some(0), queue_len.checked_sub(1)] {
                assert_eq!(
                    shuffle.manual_next(current, queue_len),
                    manual_next_index(current, queue_len)
                );
                assert_eq!(
                    shuffle.manual_prev(current, queue_len),
                    manual_prev_index(current, queue_len)
                );
                for mode in [RepeatMode::Off, RepeatMode::All, RepeatMode::One] {
                    assert_eq!(
                        shuffle.on_track_finished(mode, current, queue_len),
                        mode.next_index_on_finish(current, queue_len)
                    );
                }
            }
        }
        shuffle.on_user_select(2, 4);
        shuffle.sync_appended(4, None);
        shuffle.sync_removed(0, 3, None);
        assert_eq!(shuffle.current_or_first(3), None);
        assert!(shuffle.order.is_empty());
    }

    #[test]
    fn shuffle_toggle_and_replacement_reset_state() {
        let mut shuffle = ShuffleState::default();
        assert!(shuffle.toggle(5, Some(3)));
        assert_eq!(shuffle.order[0], 3);
        shuffle.pos = 2;
        shuffle.sync_replaced(4, Some(1));
        assert_eq!(shuffle.pos, 0);
        assert_eq!(shuffle.order[0], 1);
        assert_permutation(&shuffle.order, 4);
        assert!(!shuffle.toggle(4, Some(1)));
        assert_eq!(shuffle.pos, 0);
        assert!(shuffle.order.is_empty());
        shuffle.order = vec![0, 1];
        shuffle.pos = 1;
        shuffle.sync_replaced(2, Some(1));
        assert!(shuffle.order.is_empty());
        assert_eq!(shuffle.pos, 0);
    }

    #[test]
    fn shuffle_append_preserves_history_and_includes_new_tracks() {
        for pos in 0..6 {
            let mut shuffle = seeded_shuffle(6, None, 42);
            shuffle.pos = pos;
            let prefix = shuffle.order[..=pos].to_vec();
            shuffle.sync_appended(10, Some(prefix[pos]));
            assert_eq!(shuffle.pos, pos);
            assert_eq!(shuffle.order[..=pos], prefix);
            assert_permutation(&shuffle.order, 10);
        }
        let mut empty = seeded_shuffle(0, None, 0);
        empty.sync_appended(1, None);
        assert_eq!(empty.order, [0]);
        empty.sync_appended(5, Some(0));
        assert_eq!(empty.order[0], 0);
        assert_permutation(&empty.order, 5);
    }

    #[test]
    fn shuffle_append_rebuilds_stale_orders() {
        for order in [
            vec![0, 0, 2],
            vec![0, 1, 4],
            vec![0, 1, 2, 3, 4],
            vec![0, 1, 2, 3],
        ] {
            let mut shuffle = ShuffleState {
                enabled: true,
                order,
                pos: 2,
            };
            shuffle.sync_appended(4, Some(2));
            assert_eq!(shuffle.pos, 0);
            assert_eq!(shuffle.order[0], 2);
            assert_permutation(&shuffle.order, 4);
        }
    }

    #[test]
    fn shuffle_removal_preserves_order_and_aligns_current() {
        for pos in 0..5 {
            for removed_idx in 0..5 {
                let mut shuffle = seeded_shuffle(5, None, 42);
                shuffle.pos = pos;
                let current = shuffle.order[pos];
                let expected = shuffle
                    .order
                    .iter()
                    .copied()
                    .filter(|&idx| idx != removed_idx)
                    .map(|idx| if idx > removed_idx { idx - 1 } else { idx })
                    .collect::<Vec<_>>();
                let new_current = (current != removed_idx).then_some(if current > removed_idx {
                    current - 1
                } else {
                    current
                });
                shuffle.sync_removed(removed_idx, 4, new_current);
                assert_eq!(shuffle.order, expected);
                assert!(shuffle.pos < 4);
                if let Some(current) = new_current {
                    assert_eq!(shuffle.order[shuffle.pos], current);
                } else {
                    assert_eq!(shuffle.pos, pos.min(3));
                }
                assert_permutation(&shuffle.order, 4);
            }
        }
        let mut shuffle = ShuffleState {
            enabled: true,
            order: vec![3, 0, 2, 1],
            pos: 2,
        };
        shuffle.sync_removed(0, 3, None);
        assert_eq!(shuffle.order, [2, 1, 0]);
        assert_eq!(shuffle.pos, 1);
    }

    #[test]
    fn shuffle_removal_handles_empty_and_stale_orders() {
        let mut shuffle = seeded_shuffle(1, None, 0);
        shuffle.sync_removed(0, 0, None);
        assert!(shuffle.order.is_empty());
        assert_eq!(shuffle.pos, 0);
        shuffle.sync_removed(0, 0, None);
        assert_eq!(shuffle.pos, 0);
        shuffle.sync_removed(4, 3, Some(2));
        assert_eq!(shuffle.order[0], 2);
        assert_permutation(&shuffle.order, 3);
        shuffle.order = vec![0, 0, 2, 3];
        shuffle.sync_removed(3, 3, Some(1));
        assert_eq!(shuffle.order[0], 1);
        assert_permutation(&shuffle.order, 3);
    }

    #[test]
    fn shuffle_navigation_repairs_stale_indices_and_orders() {
        let mut shuffle = seeded_shuffle(6, Some(0), 42);
        shuffle.pos = 2;
        let expected = seeded_shuffle(6, Some(4), 7).order[1];
        assert_eq!(shuffle.manual_next_with_seed(Some(4), 6, 7), Some(expected));
        assert_eq!(shuffle.order[0], 4);
        shuffle.order = vec![0, 0, 2, 3, 4, 5];
        assert_eq!(
            shuffle.on_track_finished_with_seed(RepeatMode::Off, Some(4), 6, 7),
            Some(expected)
        );
        assert_permutation(&shuffle.order, 6);
        shuffle.pos = usize::MAX;
        assert!(shuffle.current_or_first(6).is_some());
        assert_eq!(shuffle.pos, 0);
        assert_permutation(&shuffle.order, 6);
        shuffle.order = vec![99];
        let previous = shuffle.manual_prev(Some(3), 6).unwrap();
        assert_eq!(shuffle.order[0], 3);
        assert_eq!(previous, shuffle.order[5]);
        assert_permutation(&shuffle.order, 6);
    }

    #[test]
    fn up_next_queue_operations() {
        let mk = |id: &str| Track {
            id: id.into(),
            title: id.into(),
            ..Track::default()
        };
        let mut q = UpNextQueue::new();
        assert!(q.is_empty());
        q.push_back(mk("a"));
        q.push_back(mk("b"));
        q.play_next(mk("first"));
        assert_eq!(q.len(), 3);
        assert_eq!(q.peek_front().unwrap().id, "first");
        assert!(q.move_down(0));
        assert_eq!(q.tracks()[1].id, "first");
        assert!(q.move_up(2));
        assert_eq!(q.tracks()[1].id, "b");
        assert!(!q.move_up(0));
        assert!(!q.move_down(2));
        assert_eq!(q.remove(1).unwrap().id, "b");
        assert_eq!(q.pop_front().unwrap().id, "a");
        q.clear();
        assert!(q.is_empty());
    }

    #[test]
    fn playlist_sort_modes_and_filter() {
        let tracks = vec![
            Track { id: "1".into(), title: "Zeta".into(), artist: "Beta".into(), duration: 200, ..Track::default() },
            Track { id: "2".into(), title: "alpha".into(), artist: "Alpha".into(), duration: 100, ..Track::default() },
        ];
        assert_eq!(sort_tracks(&tracks, PlaylistSortMode::Added)[0].id, "1");
        assert_eq!(sort_tracks(&tracks, PlaylistSortMode::Title)[0].id, "2");
        assert_eq!(sort_tracks(&tracks, PlaylistSortMode::Artist)[0].id, "2");
        assert_eq!(sort_tracks(&tracks, PlaylistSortMode::Duration)[0].id, "2");
        assert_eq!(PlaylistSortMode::Added.next(), PlaylistSortMode::Title);
        assert_eq!(PlaylistSortMode::from_i32(3), PlaylistSortMode::Duration);

        assert!(matches_filter("Hello World", "WORLD"));
        assert!(matches_filter("שיר ישראלי", "ישראלי"));
        assert!(!matches_filter("שיר ישראלי", "אחר"));
    }

    #[test]
    fn shuffle_peek_next_on_finish_is_non_mutating() {
        let shuffle = seeded_shuffle(4, Some(0), 99);
        assert_eq!(
            shuffle.peek_next_on_finish(RepeatMode::Off, Some(0), 4),
            Some(shuffle.order[1])
        );
        assert_eq!(shuffle.pos, 0);
        assert_eq!(
            shuffle.peek_next_on_finish(RepeatMode::One, Some(0), 4),
            Some(0)
        );
    }

    #[test]
    fn track_channel_meta_serde_backward_compat() {
        let legacy: Track = serde_json::from_str(
            r#"{"id":"abc","title":"Song","artist":"Art","url":"https://youtu.be/abc","duration":120,"source":"YouTube"}"#,
        )
        .unwrap();
        assert_eq!(legacy.channel_id, None);
        assert_eq!(legacy.channel_url, None);
        let legacy_json = serde_json::to_string(&legacy).unwrap();
        assert!(!legacy_json.contains("channel_id"));
        assert!(!legacy_json.contains("channel_url"));

        let mut with_meta = legacy;
        with_meta.channel_id = Some("UC123".into());
        with_meta.channel_url = Some("https://www.youtube.com/channel/UC123".into());
        let json = serde_json::to_string(&with_meta).unwrap();
        assert!(json.contains("\"channel_id\":\"UC123\""));
        assert!(json.contains("\"channel_url\":\"https://www.youtube.com/channel/UC123\""));
        let decoded: Track = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.channel_id.as_deref(), Some("UC123"));
        assert_eq!(
            decoded.channel_url.as_deref(),
            Some("https://www.youtube.com/channel/UC123")
        );
    }
}
