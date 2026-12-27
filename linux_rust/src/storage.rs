//! Local persistence for favorites and playlists.

use std::collections::HashSet;
#[cfg(test)]
use std::env;
use std::fs;
use std::hash::{DefaultHasher, Hasher};
use std::io::{self, Write};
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

struct LibraryLock(fs::File);

impl LibraryLock {
    fn acquire(dir: &Path) -> io::Result<Self> {
        let file = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(".library.lock"))?;
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Drop for LibraryLock {
    fn drop(&mut self) {
        // A concurrent fork can hold a duplicate descriptor until exec. Release
        // the lock explicitly on every return, including failed transactions.
        let _ = self.0.unlock();
    }
}

#[derive(Debug)]
struct Collection<T> {
    items: Vec<T>,
    revision: Option<u64>,
}

#[derive(Debug)]
pub struct Storage {
    dir: PathBuf,
    favorites: io::Result<Collection<Track>>,
    favorite_keys: HashSet<String>,
    playlists: io::Result<Collection<Playlist>>,
}

impl Storage {
    /// Uses the platform configuration directory for favorites and playlists.
    pub fn new_default() -> Self {
        Self::new_in_dir(crate::config::user_config_dir())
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
            self.add_favorite(track)
        }
    }

    /// Returns `true` when the track was newly added.
    pub fn add_favorite(&mut self, track: &Track) -> io::Result<bool> {
        if (track.id.is_empty() && track.url.is_empty()) || self.is_favorite(track) {
            return Ok(false);
        }

        let mut favorites = candidate(&self.favorites)?;
        favorites.push(track.clone());
        self.commit(Some(favorites), None)?;
        Ok(true)
    }

    /// Removes every favorite matching the track's ID or URL.
    pub fn remove_favorite(&mut self, track: &Track) -> io::Result<bool> {
        let mut favorites = candidate(&self.favorites)?;
        let before = favorites.len();
        favorites.retain(|favorite| {
            !((!track.id.is_empty() && favorite.id == track.id)
                || (!track.url.is_empty() && favorite.url == track.url))
        });

        if favorites.len() == before {
            return Ok(false);
        }
        self.commit(Some(favorites), None)?;
        Ok(true)
    }

    pub fn favorites(&self) -> &[Track] {
        self.favorites
            .as_ref()
            .map(|c| c.items.as_slice())
            .unwrap_or_default()
    }

    pub fn playlists(&self) -> &[Playlist] {
        self.playlists
            .as_ref()
            .map(|c| c.items.as_slice())
            .unwrap_or_default()
    }

    pub fn create_playlist(&mut self, name: &str) -> io::Result<usize> {
        self.create_playlist_with_tracks(name, Vec::new())
    }

    pub fn create_playlist_with_tracks(
        &mut self,
        name: &str,
        tracks: Vec<Track>,
    ) -> io::Result<usize> {
        let name = name.trim();
        self.add_playlist(Playlist {
            id: new_id(),
            name: if name.is_empty() {
                "New Playlist".into()
            } else {
                name.into()
            },
            tracks,
        })
    }

    pub fn add_playlist(&mut self, mut playlist: Playlist) -> io::Result<usize> {
        if playlist.id.is_empty() {
            playlist.id = new_id();
        }
        if playlist.name.trim().is_empty() {
            playlist.name = "Imported Playlist".into();
        }
        let mut playlists = candidate(&self.playlists)?;
        playlists.push(playlist);
        self.commit(None, Some(playlists))?;
        Ok(self.playlists().len() - 1)
    }

    pub fn rename_playlist(&mut self, index: usize, new_name: &str) -> io::Result<bool> {
        let mut playlists = candidate(&self.playlists)?;
        let Some(playlist) = playlists.get_mut(index) else {
            return Ok(false);
        };
        let new_name = new_name.trim();
        playlist.name = if new_name.is_empty() {
            "Untitled Playlist".into()
        } else {
            new_name.into()
        };
        self.commit(None, Some(playlists))?;
        Ok(true)
    }

    pub fn delete_playlist(&mut self, index: usize) -> io::Result<bool> {
        let mut playlists = candidate(&self.playlists)?;
        if index >= playlists.len() {
            return Ok(false);
        }
        playlists.remove(index);
        self.commit(None, Some(playlists))?;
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
        let mut playlists = candidate(&self.playlists)?;
        let Some(playlist) = playlists.get_mut(playlist_index) else {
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
        self.commit(None, Some(playlists))?;
        Ok(AddTrackStatus::Added)
    }

    pub fn move_track_in_playlist(
        &mut self,
        playlist_index: usize,
        from_index: usize,
        to_index: usize,
    ) -> io::Result<bool> {
        let mut playlists = candidate(&self.playlists)?;
        let Some(playlist) = playlists.get_mut(playlist_index) else {
            return Ok(false);
        };
        let len = playlist.tracks.len();
        if from_index >= len || to_index >= len || from_index == to_index {
            return Ok(false);
        }
        let track = playlist.tracks.remove(from_index);
        playlist.tracks.insert(to_index, track);
        self.commit(None, Some(playlists))?;
        Ok(true)
    }

    pub fn remove_track_from_playlist(
        &mut self,
        playlist_index: usize,
        track_index: usize,
    ) -> io::Result<bool> {
        let mut playlists = candidate(&self.playlists)?;
        let Some(playlist) = playlists.get_mut(playlist_index) else {
            return Ok(false);
        };
        if track_index >= playlist.tracks.len() {
            return Ok(false);
        }
        playlist.tracks.remove(track_index);
        self.commit(None, Some(playlists))?;
        Ok(true)
    }

    fn edit_local_tracks(&mut self, edit: impl Fn(&mut Vec<Track>) -> bool) -> io::Result<bool> {
        let mut favorites = candidate(&self.favorites)?;
        let mut playlists = candidate(&self.playlists)?;
        let favorites_changed = edit(&mut favorites);
        let mut playlists_changed = false;
        for playlist in &mut playlists {
            playlists_changed |= edit(&mut playlist.tracks);
        }
        if !favorites_changed && !playlists_changed {
            return Ok(false);
        }
        self.commit(
            favorites_changed.then_some(favorites),
            playlists_changed.then_some(playlists),
        )?;
        Ok(true)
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
        self.edit_local_tracks(|tracks| {
            let mut changed = false;
            for track in tracks {
                if track.url == old_path || track.id == old_path {
                    track.id = new_path.into();
                    track.url = new_path.into();
                    track.title = new_title.into();
                    if track.art_url == old_art {
                        track.art_url = new_art.clone();
                    }
                    changed = true;
                }
            }
            changed
        })
    }

    /// Updates cached title, artist, and art_url for every favorite and playlist entry matching `path`.
    pub fn update_local_track_metadata(
        &mut self,
        path: &str,
        title: &str,
        artist: &str,
        art_url: &str,
    ) -> io::Result<bool> {
        self.edit_local_tracks(|tracks| {
            let mut changed = false;
            for track in tracks {
                if track.url == path || track.id == path {
                    track.title = title.into();
                    track.artist = artist.into();
                    track.art_url = art_url.into();
                    changed = true;
                }
            }
            changed
        })
    }

    /// Removes every local favorite and playlist entry matching `path`.
    #[allow(dead_code)]
    pub fn remove_local_track_path(&mut self, path: &str) -> io::Result<bool> {
        self.edit_local_tracks(|tracks| {
            let before = tracks.len();
            tracks.retain(|track| !(track.url == path || track.id == path));
            tracks.len() != before
        })
    }

    fn rebuild_favorite_keys(&mut self) {
        self.favorite_keys.clear();
        for track in self
            .favorites
            .as_ref()
            .map(|c| c.items.as_slice())
            .unwrap_or_default()
        {
            if !track.id.is_empty() {
                self.favorite_keys.insert(track.id.clone());
            }
            if !track.url.is_empty() {
                self.favorite_keys.insert(track.url.clone());
            }
        }
    }

    // Serialize writers, check both snapshots and stage every change before replacing either file.
    fn commit(
        &mut self,
        favorites: Option<Vec<Track>>,
        playlists: Option<Vec<Playlist>>,
    ) -> io::Result<()> {
        let _lock = LibraryLock::acquire(&self.dir)?;
        let fav_path = self.dir.join("favorites.json");
        let list_path = self.dir.join("playlists.json");
        let mut undo = None;
        let fav = if let Some(items) = favorites {
            let original = check_revision(&fav_path, &self.favorites)?;
            // Cross-collection edits only modify existing entries. Preserve even wrapped JSON verbatim.
            if playlists.is_some() {
                undo = Some((fav_path.as_path(), Staged::write(&fav_path, &original)?));
            }
            Some((Staged::json(&fav_path, &items)?, items))
        } else {
            None
        };
        let list = if let Some(items) = playlists {
            check_revision(&list_path, &self.playlists)?;
            Some((Staged::json(&list_path, &items)?, items))
        } else {
            None
        };
        if let Some((file, _)) = &fav {
            file.install(&fav_path, None)?;
        }
        if let Some((file, items)) = list {
            file.install(&list_path, undo)?;
            self.playlists = Ok(Collection {
                items,
                revision: Some(file.revision),
            });
        }
        if let Some((file, items)) = fav {
            self.favorites = Ok(Collection {
                items,
                revision: Some(file.revision),
            });
            self.rebuild_favorite_keys();
        }
        Ok(())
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

fn candidate<T: Clone>(collection: &io::Result<Collection<T>>) -> io::Result<Vec<T>> {
    Ok(collection.as_ref().map_err(load_error)?.items.clone())
}

fn load_error(error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), error.to_string())
}

fn load_favorites(path: &Path) -> io::Result<Collection<Track>> {
    load_collection(path, &["favorites", "tracks"], valid_track)
}

fn valid_track(track: &Track) -> bool {
    !track.id.is_empty() || !track.url.is_empty()
}

fn load_playlists(path: &Path) -> io::Result<Collection<Playlist>> {
    load_collection(path, &["playlists"], |playlist: &Playlist| {
        (!playlist.id.is_empty() || !playlist.name.is_empty())
            && playlist.tracks.iter().all(valid_track)
    })
}

fn load_collection<T: serde::de::DeserializeOwned>(
    path: &Path,
    keys: &[&str],
    valid: fn(&T) -> bool,
) -> io::Result<Collection<T>> {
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
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(Collection {
                items: Vec::new(),
                revision: None,
            })
        }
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
    Ok(Collection {
        items: entries,
        revision: Some(revision(&data)),
    })
}

// Process-local comparison only. Do not retain a second copy of the library while idle.
fn revision(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

fn check_revision<T>(path: &Path, collection: &io::Result<Collection<T>>) -> io::Result<Vec<u8>> {
    let expected = collection.as_ref().map_err(load_error)?.revision;
    match fs::read(path) {
        Ok(bytes) if Some(revision(&bytes)) == expected => return Ok(bytes),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        Err(_) if expected.is_none() => return Ok(Vec::new()),
        _ => {}
    }
    Err(io::Error::other(format!(
        "{} changed on disk. Restart FlyPlayer to reload it.",
        path.display()
    )))
}

struct Staged {
    path: PathBuf,
    revision: u64,
}

impl Staged {
    fn json<T: Serialize>(path: &Path, items: &[T]) -> io::Result<Self> {
        Self::write(path, &serde_json::to_vec_pretty(items)?)
    }

    fn install(&self, target: &Path, undo: Option<(&Path, Self)>) -> io::Result<()> {
        let Err(error) = fs::rename(&self.path, target) else {
            return Ok(());
        };
        if let Some((original, mut backup)) = undo {
            if let Err(rollback) = fs::rename(&backup.path, original) {
                let recovery = std::mem::take(&mut backup.path);
                return Err(io::Error::other(format!(
                    "Playlist save failed: {error}. Could not restore favorites: {rollback}. Backup: {}",
                    recovery.display()
                )));
            }
        }
        Err(error)
    }

    fn write(path: &Path, bytes: &[u8]) -> io::Result<Self> {
        let path = path.with_extension(format!("json.{}.tmp", new_id()));
        let mut file = fs::File::create_new(&path)?;
        let staged = Self {
            path,
            revision: revision(bytes),
        };
        file.write_all(bytes)?;
        Ok(staged)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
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
    fn failed_writes_leave_collections_and_favorite_keys_untouched() {
        let dir = temp_dir("rollback");
        let a = track("a", "/a.mp3");
        let b = track("b", "/b.mp3");
        let mut storage = Storage::new_in_dir(dir.clone());
        storage.add_favorite(&a).unwrap();
        storage
            .create_playlist_with_tracks("Mix", vec![a.clone(), b.clone()])
            .unwrap();
        let lock = LibraryLock::acquire(&dir).unwrap();
        assert_eq!(
            storage.remove_favorite(&a).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(storage.add_favorite(&b).is_err());
        assert!(storage.create_playlist("New").is_err());
        assert!(storage.delete_playlist(0).is_err());
        assert!(storage.rename_playlist(0, "Renamed").is_err());
        assert!(storage.remove_track_from_playlist(0, 0).is_err());
        assert!(storage.move_track_in_playlist(0, 0, 1).is_err());
        assert!(storage.add_track_to_playlist(0, &track("c", "")).is_err());
        assert!(storage.is_favorite(&track("a", "")));
        assert!(storage.is_favorite(&track("", "/a.mp3")));
        assert!(!storage.is_favorite(&b));
        assert_eq!(storage.favorites().len(), 1);
        assert_eq!(storage.playlists().len(), 1);
        assert_eq!(storage.playlists()[0].name, "Mix");
        assert_eq!(storage.playlists()[0].tracks.len(), 2);
        assert_eq!(storage.playlists()[0].tracks[0].id, "a");
        // Simulate another process retaining the same file description after fork.
        let inherited = lock.0.try_clone().unwrap();
        drop(lock);
        storage.rename_playlist(0, "Retry").unwrap();
        drop(inherited);
        storage.add_favorite(&b).unwrap();
        let saved = Storage::new_in_dir(dir.clone());
        assert_eq!(saved.favorites().len(), 2);
        assert_eq!(saved.playlists()[0].tracks[0].id, "a");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn second_replace_failure_restores_the_original_or_retains_a_recovery_copy() {
        let dir = temp_dir("restore");
        let favorites = dir.join("favorites.json");
        let playlists = dir.join("playlists.json");
        let original = br#"{"favorites":[{"id":"original"}]}"#;
        let backup = Staged::write(&favorites, original).unwrap();
        let list = Staged::write(&playlists, b"[]").unwrap();
        fs::create_dir(&playlists).unwrap(); // A file cannot replace a directory.
        fs::write(&favorites, "[]").unwrap();
        assert!(list
            .install(&playlists, Some((&favorites, backup)))
            .is_err());
        assert_eq!(fs::read(&favorites).unwrap(), original);

        let backup = Staged::write(&favorites, original).unwrap();
        let recovery = backup.path.clone();
        fs::remove_file(&favorites).unwrap();
        fs::create_dir(&favorites).unwrap();
        let error = list
            .install(&playlists, Some((&favorites, backup)))
            .unwrap_err();
        assert!(error.to_string().contains(&recovery.display().to_string()));
        assert_eq!(fs::read(recovery).unwrap(), original);
        drop(list);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_snapshots_block_both_halves_of_local_edits_and_leave_no_temp_files() {
        let dir = temp_dir("stale");
        let mut active = Storage::new_in_dir(dir.clone());
        let mut empty = Storage::new_in_dir(dir.clone());
        let a = track("a", "/a.mp3");
        active.add_favorite(&a).unwrap();
        assert!(empty.add_favorite(&track("b", "")).is_err());
        active
            .create_playlist_with_tracks("Mix", vec![a.clone()])
            .unwrap();
        let mut stale = Storage::new_in_dir(dir.clone());
        let favorites = dir.join("favorites.json");
        let original = fs::read(&favorites).unwrap();
        active.rename_playlist(0, "New").unwrap();
        assert!(stale
            .update_local_track_path("/a.mp3", "/moved.mp3", "Moved")
            .is_err());
        assert!(stale.remove_local_track_path("/a.mp3").is_err());
        assert!(stale.is_favorite(&a));
        assert_eq!(stale.playlists()[0].tracks[0].url, "/a.mp3");
        assert_eq!(fs::read(&favorites).unwrap(), original);
        assert_eq!(Storage::new_in_dir(dir.clone()).playlists()[0].name, "New");
        assert!(!fs::read_dir(&dir).unwrap().any(|f| f
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")));
        fs::remove_file(&favorites).unwrap();
        assert!(active.remove_favorite(&a).is_err());
        assert!(!favorites.exists());
        fs::remove_dir_all(dir).unwrap();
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
            assert!(storage.commit(Some(Vec::new()), None).is_err());
            assert!(storage.commit(None, Some(Vec::new())).is_err());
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
        assert_eq!(load_favorites(&file).unwrap().items[0].id, "old");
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
