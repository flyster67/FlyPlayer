//! Local persistence for favorites and playlists.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;

use crate::types::{Playlist, Track};

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddTrackStatus {
    Added,
    Duplicate,
    InvalidPlaylist,
}

#[derive(Debug)]
pub struct Storage {
    dir: PathBuf,
    favorites: io::Result<Vec<Track>>,
    favorite_keys: HashSet<String>,
    playlists: io::Result<Vec<Playlist>>,
}

impl Storage {
    /// Uses the platform configuration directory for favorites and playlists.
    pub fn new_default() -> Self {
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
        Self::new_in_dir(base.join("flyplayer"))
    }

    pub fn new_in_dir(dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&dir);
        let favorites = load_favorites(&dir.join("favorites.json"));
        let playlists = load_playlists(&dir.join("playlists.json"));
        for error in [favorites.as_ref().err(), playlists.as_ref().err()]
            .into_iter()
            .flatten()
        {
            eprintln!("{error}");
        }
        let mut storage = Self {
            dir,
            favorites,
            favorite_keys: HashSet::new(),
            playlists,
        };
        storage.rebuild_favorite_keys();
        storage
    }

    pub fn is_favorite(&self, track: &Track) -> bool {
        (!track.id.is_empty() && self.favorite_keys.contains(&track.id))
            || (!track.url.is_empty() && self.favorite_keys.contains(&track.url))
    }

    /// Adds or removes the track and returns whether it is now a favorite.
    pub fn toggle_favorite(&mut self, track: &Track) -> io::Result<bool> {
        if self.is_favorite(track) {
            self.remove_favorite(track)?;
            Ok(false)
        } else {
            self.add_favorite(track)?;
            Ok(true)
        }
    }

    /// Returns `true` when the track was newly added.
    pub fn add_favorite(&mut self, track: &Track) -> io::Result<bool> {
        if (track.id.is_empty() && track.url.is_empty()) || self.is_favorite(track) {
            return Ok(false);
        }

        loaded_mut(&mut self.favorites)?.push(track.clone());
        if !track.id.is_empty() {
            self.favorite_keys.insert(track.id.clone());
        }
        if !track.url.is_empty() {
            self.favorite_keys.insert(track.url.clone());
        }
        self.save_favorites()?;
        Ok(true)
    }

    /// Removes every favorite matching the track's ID or URL.
    pub fn remove_favorite(&mut self, track: &Track) -> io::Result<bool> {
        let favorites = loaded_mut(&mut self.favorites)?;
        let before = favorites.len();
        favorites.retain(|favorite| {
            !((!track.id.is_empty() && favorite.id == track.id)
                || (!track.url.is_empty() && favorite.url == track.url))
        });

        if favorites.len() == before {
            return Ok(false);
        }
        self.rebuild_favorite_keys();
        self.save_favorites()?;
        Ok(true)
    }

    pub fn favorites(&self) -> &[Track] {
        self.favorites.as_deref().unwrap_or_default()
    }

    pub fn playlists(&self) -> &[Playlist] {
        self.playlists.as_deref().unwrap_or_default()
    }

    pub fn create_playlist(&mut self, name: &str) -> io::Result<usize> {
        let name = name.trim();
        loaded_mut(&mut self.playlists)?.push(Playlist {
            id: new_id(),
            name: if name.is_empty() {
                "New Playlist".into()
            } else {
                name.into()
            },
            tracks: Vec::new(),
        });
        self.save_playlists()?;
        Ok(self.playlists().len() - 1)
    }

    pub fn add_playlist(&mut self, mut playlist: Playlist) -> io::Result<usize> {
        if playlist.id.is_empty() {
            playlist.id = new_id();
        }
        if playlist.name.trim().is_empty() {
            playlist.name = "Imported Playlist".into();
        }
        loaded_mut(&mut self.playlists)?.push(playlist);
        self.save_playlists()?;
        Ok(self.playlists().len() - 1)
    }

    pub fn rename_playlist(&mut self, index: usize, new_name: &str) -> io::Result<bool> {
        let Some(playlist) = loaded_mut(&mut self.playlists)?.get_mut(index) else {
            return Ok(false);
        };
        let new_name = new_name.trim();
        playlist.name = if new_name.is_empty() {
            "Untitled Playlist".into()
        } else {
            new_name.into()
        };
        self.save_playlists()?;
        Ok(true)
    }

    pub fn delete_playlist(&mut self, index: usize) -> io::Result<bool> {
        let playlists = loaded_mut(&mut self.playlists)?;
        if index >= playlists.len() {
            return Ok(false);
        }
        playlists.remove(index);
        self.save_playlists()?;
        Ok(true)
    }

    #[allow(dead_code)]
    pub fn add_track_to_playlist(
        &mut self,
        playlist_index: usize,
        track: &Track,
    ) -> io::Result<bool> {
        Ok(self.add_track_to_playlist_checked(playlist_index, track)? == AddTrackStatus::Added)
    }

    pub fn add_track_to_playlist_checked(
        &mut self,
        playlist_index: usize,
        track: &Track,
    ) -> io::Result<AddTrackStatus> {
        let Some(playlist) = loaded_mut(&mut self.playlists)?.get_mut(playlist_index) else {
            return Ok(AddTrackStatus::InvalidPlaylist);
        };
        if playlist
            .tracks
            .iter()
            .any(|existing| existing.identity_eq(track))
        {
            return Ok(AddTrackStatus::Duplicate);
        }
        playlist.tracks.push(track.clone());
        self.save_playlists()?;
        Ok(AddTrackStatus::Added)
    }

    pub fn move_track_in_playlist(
        &mut self,
        playlist_index: usize,
        from_index: usize,
        to_index: usize,
    ) -> io::Result<bool> {
        let Some(playlist) = loaded_mut(&mut self.playlists)?.get_mut(playlist_index) else {
            return Ok(false);
        };
        let len = playlist.tracks.len();
        if from_index >= len || to_index >= len || from_index == to_index {
            return Ok(false);
        }
        let track = playlist.tracks.remove(from_index);
        playlist.tracks.insert(to_index, track);
        self.save_playlists()?;
        Ok(true)
    }

    pub fn remove_track_from_playlist(
        &mut self,
        playlist_index: usize,
        track_index: usize,
    ) -> io::Result<bool> {
        let Some(playlist) = loaded_mut(&mut self.playlists)?.get_mut(playlist_index) else {
            return Ok(false);
        };
        if track_index >= playlist.tracks.len() {
            return Ok(false);
        }
        playlist.tracks.remove(track_index);
        self.save_playlists()?;
        Ok(true)
    }

    // Check both loads before applying any cross-collection edits.
    fn collections_mut(&mut self) -> io::Result<(&mut Vec<Track>, &mut Vec<Playlist>)> {
        Ok((
            loaded_mut(&mut self.favorites)?,
            loaded_mut(&mut self.playlists)?,
        ))
    }

    /// Rewrites every favorite and playlist entry that pointed at `old_path`.
    #[allow(dead_code)]
    pub fn update_local_track_path(
        &mut self,
        old_path: &str,
        new_path: &str,
        new_title: &str,
    ) -> io::Result<bool> {
        let old_art = format!("local-art://{old_path}");
        let new_art = format!("local-art://{new_path}");
        let (favorites, playlists) = self.collections_mut()?;
        let mut favorites_changed = false;
        for track in favorites {
            if track.url == old_path || track.id == old_path {
                track.id = new_path.into();
                track.url = new_path.into();
                track.title = new_title.into();
                if track.art_url == old_art {
                    track.art_url = new_art.clone();
                }
                favorites_changed = true;
            }
        }

        let mut playlists_changed = false;
        for playlist in playlists {
            for track in &mut playlist.tracks {
                if track.url == old_path || track.id == old_path {
                    track.id = new_path.into();
                    track.url = new_path.into();
                    track.title = new_title.into();
                    if track.art_url == old_art {
                        track.art_url = new_art.clone();
                    }
                    playlists_changed = true;
                }
            }
        }

        if favorites_changed {
            self.rebuild_favorite_keys();
            self.save_favorites()?;
        }
        if playlists_changed {
            self.save_playlists()?;
        }
        Ok(favorites_changed || playlists_changed)
    }

    /// Updates cached title, artist, and art_url for every favorite and playlist entry matching `path`.
    pub fn update_local_track_metadata(
        &mut self,
        path: &str,
        title: &str,
        artist: &str,
        art_url: &str,
    ) -> io::Result<bool> {
        let (favorites, playlists) = self.collections_mut()?;
        let mut favorites_changed = false;
        for track in favorites {
            if track.url == path || track.id == path {
                track.title = title.into();
                track.artist = artist.into();
                track.art_url = art_url.into();
                favorites_changed = true;
            }
        }

        let mut playlists_changed = false;
        for playlist in playlists {
            for track in &mut playlist.tracks {
                if track.url == path || track.id == path {
                    track.title = title.into();
                    track.artist = artist.into();
                    track.art_url = art_url.into();
                    playlists_changed = true;
                }
            }
        }

        if favorites_changed {
            self.save_favorites()?;
        }
        if playlists_changed {
            self.save_playlists()?;
        }
        Ok(favorites_changed || playlists_changed)
    }

    /// Removes every local favorite and playlist entry matching `path`.
    #[allow(dead_code)]
    pub fn remove_local_track_path(&mut self, path: &str) -> io::Result<bool> {
        let (favorites, playlists) = self.collections_mut()?;
        let before = favorites.len();
        favorites.retain(|track| !(track.url == path || track.id == path));
        let favorites_changed = favorites.len() != before;

        let mut playlists_changed = false;
        for playlist in playlists {
            let before = playlist.tracks.len();
            playlist
                .tracks
                .retain(|track| !(track.url == path || track.id == path));
            if playlist.tracks.len() != before {
                playlists_changed = true;
            }
        }

        if favorites_changed {
            self.rebuild_favorite_keys();
            self.save_favorites()?;
        }
        if playlists_changed {
            self.save_playlists()?;
        }
        Ok(favorites_changed || playlists_changed)
    }

    fn rebuild_favorite_keys(&mut self) {
        self.favorite_keys.clear();
        for track in self.favorites.as_deref().unwrap_or_default() {
            if !track.id.is_empty() {
                self.favorite_keys.insert(track.id.clone());
            }
            if !track.url.is_empty() {
                self.favorite_keys.insert(track.url.clone());
            }
        }
    }

    fn save_favorites(&self) -> io::Result<()> {
        write_json(
            &self.dir.join("favorites.json"),
            self.favorites.as_ref().map_err(load_error)?,
        )
    }

    fn save_playlists(&self) -> io::Result<()> {
        write_json(
            &self.dir.join("playlists.json"),
            self.playlists.as_ref().map_err(load_error)?,
        )
    }
}

fn new_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let counter = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{:x}-{:x}", std::process::id(), nanos, counter)
}

fn loaded_mut<T>(collection: &mut io::Result<Vec<T>>) -> io::Result<&mut Vec<T>> {
    collection.as_mut().map_err(|err| load_error(err))
}

fn load_error(error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), error.to_string())
}

fn load_favorites(path: &Path) -> io::Result<Vec<Track>> {
    load_collection(path, &["favorites", "tracks"], valid_track)
}

fn valid_track(track: &Track) -> bool {
    !track.id.is_empty() || !track.url.is_empty()
}

fn load_playlists(path: &Path) -> io::Result<Vec<Playlist>> {
    load_collection(path, &["playlists"], |playlist: &Playlist| {
        (!playlist.id.is_empty() || !playlist.name.is_empty())
            && playlist.tracks.iter().all(valid_track)
    })
}

fn load_collection<T: serde::de::DeserializeOwned>(
    path: &Path,
    keys: &[&str],
    valid: fn(&T) -> bool,
) -> io::Result<Vec<T>> {
    let failure = |kind, message: String| {
        io::Error::new(
            kind,
            format!(
                "Cannot load '{}': {message}. Saving disabled.",
                path.display()
            ),
        )
    };
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(failure(err.kind(), err.to_string())),
    };
    let invalid = |err: serde_json::Error| failure(io::ErrorKind::InvalidData, err.to_string());
    let value = match serde_json::from_slice(&data).map_err(invalid)? {
        Value::Object(mut object) => keys
            .iter()
            .find_map(|key| object.remove(*key))
            .ok_or_else(|| failure(io::ErrorKind::InvalidData, "missing collection".into()))?,
        value => value,
    };
    let entries: Vec<T> = serde_json::from_value(value).map_err(invalid)?;
    if !entries.iter().all(valid) {
        return Err(failure(
            io::ErrorKind::InvalidData,
            "invalid collection entry".into(),
        ));
    }
    Ok(entries)
}

fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }

    let data = serde_json::to_string_pretty(value)
        .map_err(|error| io::Error::new(io::ErrorKind::Other, error))?;

    let mut temp = path.as_os_str().to_os_string();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);

    fs::write(&temp, data)?;
    fs::rename(temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("flyplayer-storage-{name}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn track(id: &str, url: &str) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            url: url.into(),
            ..Default::default()
        }
    }

    #[test]
    fn malformed_or_partial_collections_cannot_be_overwritten() {
        let dir = temp_dir("partial");
        let favorites = dir.join("favorites.json");
        let playlists = dir.join("playlists.json");
        for (f, p) in [
            ("[", "{}"),
            (
                r#"[{"id":"a"},false]"#,
                r#"{"playlists":[{"id":"1"},null]}"#,
            ),
            (
                r#"{"favorites":[{"url":"a"},{}]}"#,
                r#"[{"name":"p","tracks":[{}]}]"#,
            ),
        ] {
            fs::write(&favorites, f).unwrap();
            fs::write(&playlists, p).unwrap();
            let mut storage = Storage::new_in_dir(dir.clone());
            assert_eq!(
                storage.toggle_favorite(&track("b", "")).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(storage.create_playlist("new").is_err());
            assert!(storage.save_favorites().is_err());
            assert!(storage.save_playlists().is_err());
            assert_eq!(fs::read_to_string(&favorites).unwrap(), f);
            assert_eq!(fs::read_to_string(&playlists).unwrap(), p);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_playlist_load_prevents_partial_rename() {
        let dir = temp_dir("partial-rename");
        fs::write(dir.join("favorites.json"), r#"[{"id":"old"}]"#).unwrap();
        fs::write(dir.join("playlists.json"), "[").unwrap();
        let mut storage = Storage::new_in_dir(dir.clone());
        assert!(storage
            .update_local_track_path("old", "new", "Title")
            .is_err());
        assert!(storage
            .update_local_track_metadata("old", "Title", "Artist", "")
            .is_err());
        assert!(storage.remove_local_track_path("old").is_err());
        assert_eq!(storage.favorites()[0].id, "old");
        assert_eq!(storage.favorites()[0].title, "");
        assert!(storage.is_favorite(&track("old", "")));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn read_error_blocks_only_the_affected_collection_even_after_recovery() {
        let dir = temp_dir("read-error");
        let file = dir.join("favorites.json");
        fs::create_dir(&file).unwrap();
        let mut storage = Storage::new_in_dir(dir.clone());
        fs::remove_dir(&file).unwrap();
        fs::write(&file, r#"{"favorites":[{"id":"old"}]}"#).unwrap();
        assert!(storage.add_favorite(&track("new", "")).is_err());
        storage.create_playlist("available").unwrap();
        assert_eq!(load_favorites(&file).unwrap()[0].id, "old");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn loads_legacy_json_shapes() {
        let dir = temp_dir("legacy");
        fs::write(
            dir.join("favorites.json"),
            r#"[{"id":"root","title":"Root","url":"https://root"}]"#,
        )
        .unwrap();
        fs::write(
            dir.join("playlists.json"),
            r#"{"playlists":[{"id":"p1","name":"Mix","tracks":[{"id":"t1","url":"https://t1"}]}]}"#,
        )
        .unwrap();

        let storage = Storage::new_in_dir(dir.clone());
        assert_eq!(storage.favorites().len(), 1);
        assert_eq!(storage.playlists().len(), 1);
        assert_eq!(storage.playlists()[0].tracks.len(), 1);
        assert!(storage.is_favorite(&track("root", "")));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn loads_wrapped_favorites_and_playlists() {
        let dir = temp_dir("wrapped");
        fs::write(
            dir.join("favorites.json"),
            r#"{"tracks":[{"id":"wrapped","url":"https://wrapped"}],"other":1}"#,
        )
        .unwrap();
        fs::write(
            dir.join("playlists.json"),
            r#"[{"id":"p2","name":"Root array","tracks":[]}]"#,
        )
        .unwrap();

        let storage = Storage::new_in_dir(dir.clone());
        assert!(storage.is_favorite(&track("", "https://wrapped")));
        assert_eq!(storage.playlists()[0].name, "Root array");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn toggles_favorites_and_persists() {
        let dir = temp_dir("toggle");
        let mut storage = Storage::new_in_dir(dir.clone());
        let song = track("song", "https://song");

        assert!(!storage.is_favorite(&song));
        assert!(storage.toggle_favorite(&song).unwrap());
        assert!(storage.is_favorite(&song));
        assert!(storage.is_favorite(&track("song", "")));
        assert!(storage.is_favorite(&track("", "https://song")));

        let reloaded = Storage::new_in_dir(dir.clone());
        assert!(reloaded.is_favorite(&song));

        assert!(!storage.toggle_favorite(&song).unwrap());
        assert!(!storage.is_favorite(&song));
        assert!(Storage::new_in_dir(dir.clone()).favorites().is_empty());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn creates_multiple_playlists_and_reloads_all() {
        let dir = temp_dir("multi-playlist");
        let mut storage = Storage::new_in_dir(dir.clone());
        let song = track("multi-song", "https://multi-song");

        assert_eq!(storage.create_playlist("First").unwrap(), 0);
        assert_eq!(storage.create_playlist("Second").unwrap(), 1);
        assert_eq!(storage.create_playlist("Third").unwrap(), 2);
        assert!(storage.add_track_to_playlist(1, &song).unwrap());

        let reloaded = Storage::new_in_dir(dir.clone());
        let names: Vec<&str> = reloaded
            .playlists()
            .iter()
            .map(|playlist| playlist.name.as_str())
            .collect();
        assert_eq!(names, vec!["First", "Second", "Third"]);
        assert_eq!(reloaded.playlists()[1].tracks.len(), 1);
        assert_eq!(reloaded.playlists()[1].tracks[0].id, "multi-song");

        let mut after_reload = Storage::new_in_dir(dir.clone());
        assert_eq!(after_reload.create_playlist("Fourth").unwrap(), 3);

        let again = Storage::new_in_dir(dir.clone());
        let names: Vec<&str> = again
            .playlists()
            .iter()
            .map(|playlist| playlist.name.as_str())
            .collect();
        assert_eq!(names, vec!["First", "Second", "Third", "Fourth"]);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn playlist_crud() {
        let dir = temp_dir("playlists");
        let mut storage = Storage::new_in_dir(dir.clone());
        let song = track("song", "https://song");

        let index = storage.create_playlist("   ").unwrap();
        assert_eq!(storage.playlists()[index].name, "New Playlist");

        assert!(storage.rename_playlist(index, "Roadtrip").unwrap());
        assert_eq!(storage.playlists()[index].name, "Roadtrip");

        assert!(storage.add_track_to_playlist(index, &song).unwrap());
        assert_eq!(storage.playlists()[index].tracks.len(), 1);

        let reloaded = Storage::new_in_dir(dir.clone());
        assert_eq!(reloaded.playlists()[index].name, "Roadtrip");
        assert_eq!(reloaded.playlists()[index].tracks.len(), 1);

        assert!(storage.remove_track_from_playlist(index, 0).unwrap());
        assert!(storage.playlists()[index].tracks.is_empty());

        assert!(storage.delete_playlist(index).unwrap());
        assert!(storage.playlists().is_empty());
        assert!(!storage.delete_playlist(index).unwrap());

        let imported = storage
            .add_playlist(Playlist {
                id: String::new(),
                name: "   ".into(),
                tracks: vec![song.clone()],
            })
            .unwrap();
        assert_eq!(imported, 0);
        assert!(!storage.playlists()[0].id.is_empty());
        assert_eq!(storage.playlists()[0].name, "Imported Playlist");
        assert_eq!(storage.playlists()[0].tracks.len(), 1);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn updates_local_paths_in_favorites_and_playlists() {
        let dir = temp_dir("update-path");
        let mut storage = Storage::new_in_dir(dir.clone());
        let old = "/music/old.mp3";
        let new = "/music/New Title.mp3";
        let song = track(old, old);

        storage.add_favorite(&song).unwrap();
        let index = storage.create_playlist("Mix").unwrap();
        storage.add_track_to_playlist(index, &song).unwrap();

        assert!(storage
            .update_local_track_path(old, new, "New Title")
            .unwrap());
        assert_eq!(storage.favorites()[0].id, new);
        assert_eq!(storage.favorites()[0].url, new);
        assert_eq!(storage.favorites()[0].title, "New Title");
        assert_eq!(storage.playlists()[0].tracks[0].url, new);
        assert_eq!(storage.playlists()[0].tracks[0].title, "New Title");
        assert!(storage.is_favorite(&track(new, new)));

        let mut reloaded = Storage::new_in_dir(dir.clone());
        assert_eq!(reloaded.favorites()[0].url, new);
        assert_eq!(reloaded.playlists()[0].tracks[0].id, new);
        assert!(reloaded.is_favorite(&track(new, "")));

        assert!(!reloaded
            .update_local_track_path("/missing.mp3", "/other.mp3", "Other")
            .unwrap());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn removes_local_path_from_favorites_and_playlists() {
        let dir = temp_dir("remove-path");
        let mut storage = Storage::new_in_dir(dir.clone());
        let removed = "/music/gone.mp3";
        let kept = "/music/kept.mp3";
        let gone = track(removed, removed);
        let stays = track(kept, kept);

        storage.add_favorite(&gone).unwrap();
        storage.add_favorite(&stays).unwrap();
        let index = storage.create_playlist("Mix").unwrap();
        storage.add_track_to_playlist(index, &gone).unwrap();
        storage.add_track_to_playlist(index, &stays).unwrap();

        assert!(storage.remove_local_track_path(removed).unwrap());
        assert!(!storage.is_favorite(&gone));
        assert!(storage.is_favorite(&stays));
        assert_eq!(storage.favorites().len(), 1);
        assert_eq!(storage.playlists()[0].tracks.len(), 1);
        assert_eq!(storage.playlists()[0].tracks[0].url, kept);
        assert!(!storage.remove_local_track_path(removed).unwrap());

        let reloaded = Storage::new_in_dir(dir.clone());
        assert!(!reloaded.is_favorite(&gone));
        assert!(reloaded.is_favorite(&stays));
        assert_eq!(reloaded.favorites().len(), 1);
        assert_eq!(reloaded.favorites()[0].url, kept);
        assert_eq!(reloaded.playlists()[0].tracks.len(), 1);
        assert_eq!(reloaded.playlists()[0].tracks[0].id, kept);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn playlist_dedup_and_reorder_persist() {
        let dir = temp_dir("dedup-reorder");
        let mut storage = Storage::new_in_dir(dir.clone());
        let idx = storage.create_playlist("Mix").unwrap();
        let t1 = track("1", "https://example.com/1");
        let t2 = track("2", "https://example.com/2");

        assert_eq!(
            storage.add_track_to_playlist_checked(idx, &t1).unwrap(),
            AddTrackStatus::Added
        );
        assert_eq!(
            storage.add_track_to_playlist_checked(idx, &t1).unwrap(),
            AddTrackStatus::Duplicate
        );
        assert_eq!(
            storage.add_track_to_playlist_checked(idx, &t2).unwrap(),
            AddTrackStatus::Added
        );
        assert!(storage.move_track_in_playlist(idx, 1, 0).unwrap());

        let reloaded = Storage::new_in_dir(dir.clone());
        assert_eq!(reloaded.playlists()[0].tracks.len(), 2);
        assert_eq!(reloaded.playlists()[0].tracks[0].id, "2");
        assert_eq!(reloaded.playlists()[0].tracks[1].id, "1");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn updates_local_metadata_in_favorites_and_playlists() {
        let dir = temp_dir("update-metadata");
        let mut storage = Storage::new_in_dir(dir.clone());
        let path = "/music/song.mp3";
        let song = track(path, path);

        storage.add_favorite(&song).unwrap();
        let index = storage.create_playlist("Mix").unwrap();
        storage.add_track_to_playlist(index, &song).unwrap();

        assert!(storage
            .update_local_track_metadata(
                path,
                "Updated Title",
                "Updated Artist",
                "local-art:///music/song.mp3"
            )
            .unwrap());

        assert_eq!(storage.favorites()[0].title, "Updated Title");
        assert_eq!(storage.favorites()[0].artist, "Updated Artist");
        assert_eq!(
            storage.favorites()[0].art_url,
            "local-art:///music/song.mp3"
        );
        assert_eq!(storage.playlists()[0].tracks[0].title, "Updated Title");
        assert_eq!(storage.playlists()[0].tracks[0].artist, "Updated Artist");
        assert_eq!(
            storage.playlists()[0].tracks[0].art_url,
            "local-art:///music/song.mp3"
        );

        let mut reloaded = Storage::new_in_dir(dir.clone());
        assert_eq!(reloaded.favorites()[0].title, "Updated Title");
        assert_eq!(reloaded.favorites()[0].artist, "Updated Artist");
        assert_eq!(reloaded.playlists()[0].tracks[0].title, "Updated Title");
        assert_eq!(reloaded.playlists()[0].tracks[0].artist, "Updated Artist");
        assert!(!reloaded
            .update_local_track_metadata("/missing.mp3", "Title", "Artist", "")
            .unwrap());

        fs::remove_dir_all(dir).unwrap();
    }
}
