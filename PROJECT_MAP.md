# FlyPlayer — Project Map

> **Last verified:** 2026-12-09 · **FlyPlayer v1.0.6** · Paths, symbols, and callbacks checked against disk.

---

## 1. System Overview & Active vs. Legacy Boundaries

| Component | Location | Notes |
|---|---|---|
| **Active codebase** | `linux_rust/` | Rust + Slint + libmpv. Single binary. |
| **Build output** | `linux/flyplayer` | Release binary copied from `linux_rust/target/release/flyplayer` |
| **Symlink** | `linux/flyplayer-linux` | Created by `make all` |
| **Windows release** | `.github/workflows/release.yml` | Manual dispatch or `v*` tags; MSVC x86_64 ZIP artifact, attached to GitHub Releases on tags. |
| **Android release** | `android/` | APK port by [@idanknafo](https://github.com/idanknafo); prebuilt APKs hosted on [GitHub Releases](https://github.com/flyster67/FlyPlayer/releases), excluded from git. |
| **Vendored patch** | `linux_rust/vendor/softbuffer/` | `Cargo.toml` → `[patch.crates-io] softbuffer = { path = "vendor/softbuffer" }` |
| **Argb8888 patch file** | `linux_rust/vendor/softbuffer/src/backends/wayland/buffer.rs` | Lines 102, 142: `wl_shm::Format::Argb8888` (not `Xrgb8888`) — enables per-pixel alpha for Wayland transparency |
| **Legacy backup** | `linux_baseline/` | **DO NOT EDIT.** Qt6/C++ reference. No build targets. |
| **Benchmark script** | `measure_runs.py` | Python 3. 3 runs × 10 samples/sec, reports S3/S10/VmHWM medians. |

### Verified Metrics (do not re-run)

| Metric | Value |
|---|---|
| `cargo test` | 139 passed, 0 failed, 0 warnings (v1.0.6, 2026-12-09) |
| `make -B -C linux` | Clean release build, 0 warnings |
| Historical median S10 & Peak VmHWM (clean XDG) | **57,984 kB (56.62 MB)** (≤ 58.5 MB target) |
| Median S10 & Peak VmHWM (v1.0.6, clean XDG, 2026-12-09) | **55,036 kB (53.75 MB)** |
| Populated-cache Median S10 & Peak VmHWM (2026-12-07) | **68,104 kB (66.51 MB)**; Private_Dirty **19,608 kB (19.15 MB)** |
| Idle CPU | **0.00%** (`mpv_set_wakeup_callback`; v1.0.6, 2026-12-09) |

---

## 2. Directory & Module Map

| Path | Core Responsibility | Key Public Types / Entry Points | Threading / Side Effects |
|---|---|---|---|
| `linux_rust/Cargo.toml` | Package manifest (`flyplayer 1.0.6`). Deps: slint 1.19 (software renderer, winit), serde/serde_json, ureq (TLS), image, libc. `[patch.crates-io]` redirects softbuffer. Release: `opt-level="z"`, `lto="thin"`, `codegen-units=1`, `strip=true`, `panic="abort"`. | — | — |
| `linux_rust/build.rs` | Links `libmpv`, uses `MPV_LIB_DIR` for Windows import-library search, compiles `ui/app.slint`. On Windows only, tracks `assets/flyplayer.rc`/`flyplayer_icon.ico`, runs MSVC `rc.exe` in `assets/` to create `OUT_DIR/flyplayer.res`, and links it directly into the `flyplayer` binary. | — | Build time only; Linux build-script behavior unchanged; no new Cargo crates. |
| `linux_rust/src/main.rs` | App entry point. Creates `AppState`, wires all Slint callbacks, runs event loop. Contains `AppState` struct, `GLOBAL_STATE` thread-local, `generate_frosted_grain_image()`, `apply_theme()`, `play_track_at()`, `spawn_search()`, `spawn_local_scan()`, `spawn_startup_prefetch()`, `flush_dirty_volume()`, settings modal helpers. | `fn main()`, `AppState`, `GLOBAL_STATE`, `make_search_callback()` | Single-threaded Slint event loop. Spawns worker threads via `std::thread::spawn` for search/local-scan/prefetch. `slint::invoke_from_event_loop` marshals results back. |
| `linux_rust/src/types.rs` | Shared domain types, zero-crate shuffle engine, and allocator trimming. | `SourceMode` (YouTube/SoundCloud/Local/Favorites/Playlists), `RepeatMode` (Off/All/One), `ShuffleState` (SplitMix64 + Fisher-Yates), `Track` (serde, `identity_eq`, `key`), `Playlist`, `format_duration()`, `trim_allocator()` | `trim_allocator()` calls Linux `libc::malloc_trim(0)` to release unused allocator memory after transient work; no-op on other platforms. Domain types perform no I/O. |
| `linux_rust/src/mpv_ffi.rs` | Raw `extern "C"` bindings to libmpv. Wakeup-callback event loop. | `AudioEngine` (`new`, `play`, `toggle_play_pause`, `resolve_file_loaded_autoplay`, `stop`, `seek_absolute`, `seek_relative`, `set_volume`, `cycle_repeat`, `drain_events`), `MpvUpdate` enum, `wakeup_trampoline` | `mpv_set_wakeup_callback` → `Arc<dyn Fn()>` → `slint::invoke_from_event_loop`. **Zero CPU at idle.** `AudioEngine` stores `autoplay_on_load` flag; `resolve_file_loaded_autoplay()` gates pause-during-load. All `EOF` events emit `MpvUpdate::TrackFinished` for `main.rs` repeat handling. |
| `linux_rust/src/search.rs` | Direct YouTube InnerTube fast path, `ytInitialData` HTML fallback, streaming yt-dlp fallback, and stream URL resolution. | `SearchManager` (`search`, continuation-based `load_more`, `cancel`), `SearchEvent`, `normalize_cache_query()`, `is_rtl_text()`, `is_rtl_track()`, `resolve_stream_url()`, `resolve_playlist_url()`, `parse_track_json()`, `format_yt_dlp_error()` | Worker threads; `AtomicU64` cancellation. Lazy shared `OnceLock<ureq::Agent>` initializes on first direct search. `PageLruCache` (25 entries) and continuation tokens use normalized queries. Optimized yt-dlp flags; first 3 fallback tracks streamed individually, then batches of 5 / 50ms via `mpsc::channel`. |
| `linux_rust/src/cache.rs` | Persistent recent/played mix cache with normalized query keys, instant startup tracks, and background stream URL pre-warming. | `TrackCache` (`load_default`, `save`, `record_search_results`, `record_play`, `set_stream_url`, `get_fresh_stream_url`, `recent_mix`, `top_prefetch_candidates`), `CachedTrack` | JSONL file I/O. `normalize_cache_query()` standardizes stored `last_query` values and per-query pruning. Max 200 entries (`MAX_ENTRIES`). Score = `last_used_ts + play_count × 600`. Stream URL TTL: `STREAM_URL_TTL_SECS` (2h, set in `main.rs`). Atomic rename on save. |
| `linux_rust/src/config.rs` | INI config loading/saving/polling. Volume persistence. | `AppConfig`, `BackgroundMode` (Transparent/Wallpaper/Color), `ConfigWatcher` (`new`, `mark_synced`, `poll_changed`), `parse_hex_rgb()`, `load_volume()`/`save_volume()`, `volume_to_mpv()`/`mpv_to_volume()`, `clamp_volume_scalar()` | Filesystem: atomic tmp+rename save. `ConfigWatcher` polls mtime every 1200ms (timer in `main.rs`). `mark_synced()` suppresses self-reload after save. Settings modal open → poll skipped (`show-settings-modal` guard). |
| `linux_rust/src/discord_rpc.rs` | Zero-crate Linux Unix-socket Discord Rich Presence IPC client. | `DiscordRpc` (`from_config`, `update`, `state`, `is_connected`, `shutdown`), `PlaybackSnapshot`, `STATE_OFF`/`STATE_WAITING`/`STATE_CONNECTED` | Optional 128 KB worker thread spawned when `discord_rpc` is enabled. Empty/whitespace `discord_client_id` falls back to built-in `DEFAULT_DISCORD_CLIENT_ID` (`1578586205388284147`); custom override optional. 500ms debounce, 5s→30s→60s backoff while playing, `AtomicU8` state, clean `CLOSE` on drop/exit. |
| `linux_rust/src/updater.rs` | GitHub latest-release check and numeric version comparison; current version comes from Cargo. | `CURRENT_VERSION`, `UpdateCheckResult`, `parse_semver()`, `is_newer_version()`, `parse_latest_release_json()`, `check_latest()`, `launch_windows_updater()` (Windows), `open_linux_update_hint()` (Linux) | `main.rs` checks on a worker thread and marshals results to Slint. `ureq` timeout 8s, response cap 256 KB. Windows launches bundled `update.ps1` with wait/relaunch options; Linux opens the release page and displays the update-script hint. |
| `linux_rust/assets/` | Source `flyplayer_icon.png` (2048×2048), runtime `flyplayer_icon_64.png` (64×64), Windows `flyplayer_icon.ico`, and resource script `flyplayer.rc`. | — | Slint uses the 64×64 PNG for the window icon (16 KiB decoded RGBA before backend copies); the large source PNG is not loaded for it. |
| `linux_rust/src/storage.rs` | Local persistence for favorites and playlists. | `Storage` (`new_default`, `is_favorite`, `toggle_favorite`, `add_favorite`, `remove_favorite`, `favorites`, `playlists`, `create_playlist`, `add_playlist`, `rename_playlist`, `delete_playlist`, `add_track_to_playlist`, `remove_track_from_playlist`) | JSON file I/O via atomic tmp+rename. `HashSet<String>` fast favorite lookup by id+url. Loads both root-array `[…]` and wrapped `{favorites:[…]}` / `{playlists:[…]}` JSON shapes (C++ schema compat). |
| `linux_rust/src/art.rs` | Async album art downloader, resizer, ambient color extractor, and disk/memory LRU cache. | `ArtManager` (`new`, `get_cached`, `request`), `ArtResult` (thumb 46×46, cover 216×216, ambient_rgb), `extract_ambient_rgb()` | 2 worker threads (`WORKER_THREADS`, 256 KiB stack) share a lazy `OnceLock<ureq::Agent>`, initialized on first network download (5s timeout, 15 MB max). `mpsc::channel` job queue. Disk cache: `~/.cache/flyplayer/art/{fnv1a_hash}_thumb.png` / `_cover.png`. Memory LRU: 48 entries. Download buffers are dropped before allocator trimming. Ambient: 24-bin HSV histogram → dominant hue → clamped S/V. |
| `linux_rust/src/playlist_share.rs` | `GP1:` share code encode/decode. Clipboard (`wl-copy`). Import extraction (share code / Spotify playlist or album / URL / JSON fallback). | `encode_playlist()`, `decode_share_code()`, `extract_from_text()` → `ExtractedPlaylist`, `resolve_decoded_playlist()`, `SharedEntry` (Remote/Local), `DecodedPlaylist`, `ResolvedImport`, `copy_to_clipboard()` | URL-safe Base64 (no `=` padding, `-_` alphabet). Local tracks serialized as `["", display_name, "", "", "", duration, "local", byte_size, fingerprint]` — **never exposes filesystem paths**. Max code 256 KB, decoded 512 KB. `wl-copy` via `stdin` pipe. |
| `linux_rust/src/spotify_port.rs` | Zero-auth Spotify playlist and album porting: URL/URI resource parser, `__NEXT_DATA__` embed extractor, 2-stage YouTube→SoundCloud scored matcher. | `extract_spotify_resource()`, `extract_spotify_playlist_id()`, `fetch_spotify_playlist()`, `parse_spotify_embed_html()`, `parse_spotify_embed_html_for_kind()`, `score_candidate()`, `match_spotify_track_with()`, `port_spotify_playlist()`, `unique_playlist_name()`, `PortResult`, `SpotifyResource`, `SpotifyResourceKind`, `SpotifyTrack`, `SpotifyPlaylistData` | `ureq` playlist/album embed fetch (10s timeout, 4 MB cap); album imports use `Album — Artist` naming and fall back to the primary album artist for matching. 3-worker `std::thread::scope` pool (`CONCURRENCY = 3`, 150ms stagger), preserves track order, `AtomicBool` cancel flag, `yt-dlp --flat-playlist -j` search. |
| `linux_rust/src/local.rs` | Local file scanning, folder/image picker dialogs, FNV-1a fingerprinting, byte-preserving rename. | `scan_folder()`, `track_from_local_path()`, `rename_local_file()`, `sanitize_track_title()`, `compute_file_fingerprint()`, `LocalIndex` | Recursive `fs::read_dir` scan. Audio exts: mp3/m4a/mp4/flac/wav/ogg/opus. `fnv1a_64` fingerprint (≤192 KB full, >192 KB 3×64 KB windows + size). |
| `linux_rust/src/mp4_extract.rs` | Single-slot background MP4→MP3 extractor via `ffmpeg`. | `Mp4Extractor` (`new`, `start`, `is_busy`), `part_and_final_paths()`, `extract_mp3_with_bin()` | `concurrency = 1`. Writes `.<stem>.mp3.part` in same dir, atomic `rename(2)` to `<stem>.mp3`. |
| `linux_rust/src/tiktok.rs` | 2-tier TikTok audio importer, URL matcher, self-healing `tiktok_index.json` dedup cache. | `TiktokManager` (`new`, `start_extract`, `cancel`), `TiktokIndex`, `TiktokExtractOutcome`, `is_tiktok_url()`, `extract_tiktok_url()` | Tier 1 `yt-dlp` (`--paths temp:<tiktok_dir>/.staging`); Tier 2 `ureq` + `serde_json` (`tikwm` API, 5s timeout, 15 MB cap) + optional `ffmpeg`. |
| `linux_rust/ui/app.slint` | Full UI declaration; `AppWindow.icon` loads `../assets/flyplayer_icon_64.png` via `@image-url`. | `TrackItem` (`is-rtl`), `PlaylistCardItem` structs; `Theme` global; `AppWindow` (`search-is-rtl`) component with 50+ properties, 25+ callbacks | Declarative. Automatic RTL alignment for the search bar and track title/artist rows. Frameless (`no-frame: true`), transparent background. 5-tab source switcher (YouTube/SoundCloud/Local/Favorites/Playlists). Glass shell: wallpaper layer → tint → ambient radial gradient → frosted grain → specular rim. |
| `linux_rust/vendor/softbuffer/src/backends/wayland/buffer.rs` | Vendored Wayland SHM buffer. Patched to use `Argb8888` format for per-pixel alpha compositing. | `WaylandBuffer` (`new`, `resize`, `attach`, `released`, `mapped_mut`), `create_memfile()` | Wayland `wl_shm_pool`. `memfd_create` + `MmapMut`. `AtomicBool` release tracking. Pool grows to next power-of-2. |
| `linux/Makefile` | Build orchestration. | Targets: `all`, `install`, `clean`, `test` | Calls `cargo build --release`, copies binary, creates the `flyplayer-linux` symlink. `test` target runs `cargo test` + `measure_runs.py`. |
| `linux/config.config` | Default config file (plain-text INI). | Keys: `opacity`, `background_mode`, `wallpaper_path`, `bg_hex`, `card_hex`, `border_hex`, `accent_hex`, `frosted_grain`, `startup_prefetch_count`, `tiktok_dir`, `tiktok_fallback_api`, `discord_rpc`, `discord_rpc_show_song`, `discord_client_id`, `discord_rpc_icon_key` | — |
| `scripts/install.ps1` | Windows quick install from the latest GitHub Release ZIP. | 1-line PowerShell install command in `README.md` | Installs to `%LOCALAPPDATA%/FlyPlayer`, preserves existing `config.config`, creates a Start menu shortcut, and launches the app. |
| `scripts/update.ps1` | Windows updater for an existing installation. | `-WaitPid`, `-InstallDir`, `-Relaunch` | Downloads and stages the latest release, replaces app files, preserves existing `config.config`, updates `version.txt`, and optionally relaunches. |
| `scripts/Update-FlyPlayer.bat` | Windows manual update entry point. | Double-click from the installation folder | Runs adjacent `update.ps1` with `-Relaunch`. |
| `scripts/update.sh` | Linux source-checkout updater. | `./scripts/update.sh` | Runs `git pull --ff-only` and `make -B -C linux` from the repository root. |
| `android/` | Android APK release documentation and images. | `INSTALL.txt` (Samsung Galaxy steps and checklist), `README.md` (downloads, features, installation, checklist), `screenshots/` (Favorites, Playlists, Now Playing) | APKs live on GitHub Releases: size-optimized `FlyPlayer.apk` (~2.70 MiB), unoptimized `FlyPlayer-backup.apk` (~18.04 MiB) for search/playback failures. `.gitignore` excludes Android build outputs, APKs, local properties, and signing keys; Android screenshots are explicitly included. |
| `measure_runs.py` | RAM benchmark harness. | `run_single()`, `main()` | Spawns binary, samples `/proc/{pid}/status` (VmRSS/VmHWM) every 1s for 10s, 3 runs, reports medians. |

---

## 3. Runtime Architecture & Data Flows

### Wayland Transparency & Glass Rendering

- **`Argb8888`** format in vendored `softbuffer/src/backends/wayland/buffer.rs` (lines 102, 142) enables per-pixel alpha.
- **`BackgroundMode`** enum (`config.rs`): `Transparent` (0, desktop shows through), `Wallpaper` (1, image behind glass), `Color` (2, solid `bg_hex`).
- Glass stack in `app.slint` (line 478–526): optional wallpaper image → `bg_color.with-alpha(opacity)` tint → `ambient_color` radial gradient (album-art derived) → procedural frosted grain (128×128 deterministic PRNG texture, `generate_frosted_grain_image()` in `main.rs`) → specular rim border (3-stop linear gradient).
- **`apply_theme()`** (`main.rs:112`) pushes `AppConfig` values + ambient RGB to the `Theme` global.

### mpv Playback Lifecycle

1. `AudioEngine::new()` creates mpv context with `vo=null`, `vid=no`, `audio-display=no`, `ytdl=yes`, `load-scripts=yes`, `cache=yes`, `cache-secs=30`, `osc=no`, `osd-level=0`, `load-osd-console=no`, `load-stats-overlay=no`, `load-auto-profiles=no`, `sub-auto=no`, observes `time-pos`/`duration`/`pause`.
2. `mpv_set_wakeup_callback` → `wakeup_trampoline` → `slint::invoke_from_event_loop` → `drain_events()`. **Zero idle CPU.**
3. `play()` sets `autoplay_on_load = true`, issues `loadfile` async command.
4. On `MPV_EVENT_FILE_LOADED` → `resolve_file_loaded_autoplay()`: if `autoplay_on_load` is true, unpauses; if false (user toggled pause mid-load), stays paused. This is the **mid-load pause guard**.
5. Double-click / Return in track list → `track-activated` callback → `play_track_at()`. First play also triggered by play-pause when `current_track.is_none()`.
6. On `TrackFinished`: `RepeatMode::One` re-calls `play()` with same URL (inside `drain_events`); `RepeatMode::All` wraps around queue; `RepeatMode::Off` advances or stops.
7. **Fallback URL**: if a cached direct stream URL fails, `fallback_url` (original webpage URL) is tried; expired stream entry is cleared from cache.

### Volume Restore & Debounce

- Volume stored as `0.01..1.0` scalar in `~/.config/flyplayer/volume`.
- On startup: `load_volume()` → `volume_to_mpv()` → `set_volume()`.
- On drag: `on_volume_changed` sets mpv volume immediately, marks `volume_dirty = true`, starts 350ms debounce timer.
- On close / `on_close_requested`: `flush_dirty_volume()` writes final value. Also called on `close_window` callback.
- Conversion: `volume_to_mpv(scalar)` = `(scalar × 100).round()`, `mpv_to_volume(vol)` = `clamp(vol/100, 0.01, 1.0)`.

### Search Pipeline (`search.rs`)

1. `SearchManager::search()` cancels the previous generation. `normalize_cache_query()` collapses whitespace and lowercases ASCII for `(source, query, start, end)` page keys; non-ASCII text is preserved. `PageLruCache` holds 25 pages.
2. On a cache miss, a worker handles non-URL YouTube queries through a direct InnerTube POST (~400–650 ms). A shared lazy `OnceLock<ureq::Agent>` initializes on first use (4s connect / 5s total timeout; responses capped at 2 MiB).
3. If the first InnerTube page fails, fetch YouTube search HTML and parse `ytInitialData`; if that fails, use yt-dlp. URL searches and other sources use yt-dlp directly.
4. `load_more()` requests 20-track pages using InnerTube continuation tokens keyed by normalized query and page start. Missing or failed continuations fall back to yt-dlp pagination.
5. Optimized yt-dlp flags: `--no-config --lazy-playlist --flat-playlist -j --no-warnings --ignore-errors --skip-download --no-check-formats --socket-timeout 10`, plus `--playlist-start N --playlist-end M`; YouTube adds `--extractor-args youtube:skip=dash,hls,translated_subs`.
6. The fallback `BufReader` parses JSON lines → `mpsc::channel` → collector: first 3 tracks emitted individually (`STREAM_FIRST_INDIVIDUAL`), then batches of up to 5 / 50ms. Empty YouTube results retain punctuation-normalization and YouTube Music retries.
7. Direct and fallback results populate the page cache and emit `SearchEvent` callbacks → `slint::invoke_from_event_loop`. Generation checks at I/O boundaries discard stale results; transient response buffers are dropped before `types::trim_allocator()`.

### Cache & Prefetch (`cache.rs`)

- `TrackCache` stores `recent_cache.jsonl` (max 200 `CachedTrack` entries).
- `record_search_results()` and per-query pruning use `normalize_cache_query()` for consistent `last_query` keys across whitespace and ASCII-case variations.
- `recent_mix(source, limit)` returns top tracks by score for empty-search instant startup.
- `top_prefetch_candidates()` returns tracks without fresh stream URLs.
- `spawn_startup_prefetch()` (`main.rs:621`) resolves stream URLs via `yt-dlp -g` on background thread, stores with 2h TTL.

### Playlist Share (`playlist_share.rs` + `local.rs`)

- **Encode**: `GP1:` + URL-safe Base64 of compact JSON `[name, [[id, title, artist, url, art_url, duration, source], ...]]`.
- **Local tracks in share codes**: serialized as `["", display_name, "", "", "", duration, "local", byte_size, fnv1a_fingerprint]`. **Never contain filesystem paths.**
- **Import resolution**: `resolve_decoded_playlist()` matches `SharedEntry::Local` via two-stage `LocalIndex::resolve_match(byte_size, fingerprint)`:
  1. Filter by `byte_size` match.
  2. Lazily compute `fnv1a_64` fingerprint (`compute_file_fingerprint`) on first size-match; compare.
- Unresolved locals → skip notice: `"Did not transfer song: (<name>)---- because it was local"` (control chars stripped).
- **`extract_from_text()`**: tries `GP1:` share code → bare URL → embedded JSON `{tracks:[…]}` → track array `[…]`.
- Spotify playlist and album links/URIs enter the same import modal, 3-worker scored YouTube → SoundCloud matcher, progress/cancel flow, atomic `playlists.json` save, and completion dialog; albums are named `Album — Artist` when an artist is present.

### Config Watcher (`config.rs`)

- `ConfigWatcher::new(path)` records initial mtime.
- `poll_changed()` (called every 1200ms by `config_timer` in `main.rs:1583`) compares mtime; returns new `AppConfig` only if file changed.
- **`mark_synced()`**: called after `AppConfig::save()` to update mtime, preventing self-reload.
- **Settings modal guard** (`main.rs:1585`): when `show-settings-modal` is true, poll is skipped entirely.
- `AppConfig::save()` writes via atomic tmp+rename.

### Windows Portability Shims

- `#[cfg(windows)]` branches preserve Unix behavior: `config.rs` and `storage.rs` use `%APPDATA%/flyplayer` for config, volume, favorites, and playlists; `cache.rs`, `art.rs`, and TikTok storage use `%LOCALAPPDATA%/flyplayer`; `local.rs` defaults to `%USERPROFILE%/Music`.
- `local.rs` uses PowerShell/Windows Forms folder and image pickers; clipboard access uses PowerShell `Get-Clipboard` (`main.rs`) and `clip` (`playlist_share.rs`).
- `discord_rpc.rs` connects to Windows named pipes (`\\.\pipe\discord-ipc-{0..9}`) instead of Unix sockets. `tiktok.rs` cancels Windows children with `taskkill`; `mpv_ffi.rs` keeps the locale shim Unix-only.
- `main.rs` selects the Windows GUI subsystem; `types.rs::hide_window()` sets `CREATE_NO_WINDOW` for helper processes (no-op elsewhere). `build.rs` reads `MPV_LIB_DIR` for the generated MSVC `mpv.lib`.

---

## 4. Slint UI Contract (`ui/app.slint` ↔ `main.rs`)

### Globals

| Global | Properties |
|---|---|
| `Theme` | `opacity`, `bg-mode` (0/1/2), `has-wallpaper`, `wallpaper-image`, `bg-color`, `card-color`, `border-color`, `accent-color`, `ambient-color`, `grain-alpha`, `grain-image` |

### Structs

| Struct | Fields |
|---|---|
| `TrackItem` | `id`, `title`, `artist`, `duration-str`, `source`, `has-art`, `art` (image), `is-favorite`, `is-mp4`, `can-rename`, `is-rtl` |
| `PlaylistCardItem` | `id`, `name`, `count`, `expanded`, `tracks: [TrackItem]` |

### Key AppWindow Properties (bound in `main.rs`)

- **Source/search**: `active-source` (0–4), `search-query`, `search-is-rtl`, `status-text`, `status-is-error`, `show-retry`, `show-load-more`, `is-loading`
- **Track list**: `tracks: [TrackItem]`, `selected-index`, `playing-index`
- **Now playing**: `current-title`, `current-artist`, `current-has-art`, `current-art`, `current-is-fav`, `is-playing`, `repeat-label`, `shuffle-enabled`, `position-sec/str`, `duration-sec/str`, `volume`, `seek-dragging` (guards seek previews from playback ticks)
- **Playlists**: `playlist-names: [string]`, `playlist-cards: [PlaylistCardItem]`, `active-playlist-index`, `selected-playlist-index`, `selected-playlist-track-index`, `playing-playlist-index`, `show-playlist-picker`, `picker-track-index`, `picker-playlist-index`
- **Modals**: `show-settings-modal`, `cfg-opacity/bg-mode/wallpaper-path/bg-hex/card-hex/border-hex/accent-hex/frosted-grain/prefetch-count` + `cfg-*-preview` colors + `cfg-discord-rpc`, `cfg-discord-rpc-show-song`, `cfg-discord-client-id`, `cfg-discord-rpc-status`; `show-name-modal`, `modal-is-rename`, `rename-track-mode`, `rename-track-index`, `modal-input`; `show-delete-modal`, `delete-track-index`, `delete-track-title`; `show-share-modal`, `share-is-import`, `share-text`, `share-status`, `spotify-porting`, `spotify-port-progress`; `show-spotify-done-modal`, `spotify-done-summary`, `spotify-done-note`, `spotify-failed-tracks`; `show-tiktok-modal`, `tiktok-modal-state`, `tiktok-url-input`, `tiktok-status`, `tiktok-ready-title`, `tiktok-already-in-library`; `mp4-extracting`
- **Settings updates**: `updater-current-version`, `updater-status-text`, `updater-checking`, `updater-has-update`

### RTL Alignment

- `search::is_rtl_text()` detects the first strong directional character, including Hebrew and Arabic ranges, while skipping neutral punctuation, digits, and emoji.
- `search::is_rtl_track()` checks the title, then the artist when the title is neutral. `main.rs` sets `TrackItem.is-rtl` and `AppWindow.search-is-rtl`; Slint uses these flags for right-to-left alignment in the search bar and track title/artist rows.

### Callbacks (all wired in `main.rs`)

| Category | Callbacks |
|---|---|
| Window | `drag-window`, `minimize-window`, `maximize-window`, `close-window` |
| Navigation | `source-selected(int)`, `search-changed(string)`, `search-submitted(string)`, `retry-search`, `load-more`, `browse-local` |
| Tracks | `track-activated(int)`, `track-fav-toggled(int)`, `extract-mp3(int)`, `open-rename-track(int)`, `rename-local-track(int,string)`, `open-delete-track(int)`, `confirm-delete-local-track(int)` |
| TikTok | `tiktok-paste-clipboard`, `tiktok-start-extract(string)`, `tiktok-cancel-extract`, `tiktok-play-now(string)`, `tiktok-finish-ready(string)` |
| Playlists | `playlist-toggle-expanded(int)`, `playlist-track-activated(int,int)`, `playlist-track-fav-toggled(int,int)`, `playlist-track-remove(int,int)` |
| Transport | `play-pause`, `prev-track`, `next-track`, `cycle-repeat`, `toggle-shuffle`, `shuffle-favorites`, `shuffle-playlist(int)`, `toggle-current-fav`, `seek-preview(float)`, `seek-to(float)`, `cancel-seek()`, `volume-changed(float)` |
| Playlist CRUD | `new-playlist(string)`, `rename-playlist(int,string)`, `delete-playlist(int)`, `assign-to-playlist(int,int,int)`, `share-playlist(int)`, `copy-share-code(string)`, `import-playlist(string)`, `cancel-spotify-port()` |
| Keyboard | `key-shortcut(string)` — `"seek_back"` (−5s), `"seek_fwd"` (+5s); Space=play-pause, R=cycle-repeat, S=toggle-shuffle, Return=activate selected, Escape=close modals |
| Settings | `open-settings`, `preview-settings`, `save-settings`, `cancel-settings`, `browse-wallpaper`, `check-updates`, `apply-update` |

### Slint Components (internal)

| Component | Purpose |
|---|---|
| `GlassButton` | Reusable glass-effect button with `active`, `enabled`, `clicked` |
| `FluidSlider` | Seek / volume / settings slider from `ui/fluid-slider.slint`: live-drag with `value`, `maximum`, `dragging`, `moved(float)`, `released(float)`, `cancelled()`. Requested 70ms click-jump easing is pending; current click jumps snap immediately. |
| `TrackRow` | Single track row with art, title, artist, duration, fav/remove buttons |
| `ColorHexRow` | Settings modal hex color editor with live preview |

---

## 5. On-Disk Files & Schemas

| File | Path | Format | Notes |
|---|---|---|---|
| **Config** | `linux/config.config` or `~/.config/flyplayer/config.config` | Plain-text INI (`key = value`). `#`/`;` comments. | Search order: `./config.config` → `./linux/config.config` → exe dir → XDG. 9 keys (see §2 table). `opacity` clamped 0.0–1.0, `frosted_grain` 0.0–0.25, `startup_prefetch_count` 0–10. `background_mode` accepts aliases: `desktop`→transparent, `image`→wallpaper, `solid`→color. |
| **Volume** | `~/.config/flyplayer/volume` | Single float `0.01..1.0` + newline. | Atomic tmp+rename. Missing/malformed → `1.0`. |
| **Favorites** | `~/.config/flyplayer/favorites.json` | JSON: root array `[Track, ...]` or wrapped `{"favorites":[…]}` / `{"tracks":[…]}`. | C++ compat: accepts both shapes on load, saves as root array. `Track` has `artUrl` alias for `art_url`. |
| **Playlists** | `~/.config/flyplayer/playlists.json` | JSON: root array `[Playlist, ...]` or wrapped `{"playlists":[…]}`. | C++ compat: same dual-shape loading. Each `Playlist` has `id`, `name`, `tracks: [Track]`. |
| **Recent cache** | `~/.config/flyplayer/recent_cache.jsonl` | Newline-delimited JSON. Each line: `CachedTrack` with fields: `track`, `last_query`, `last_used_ts`, `play_count`, `stream_url`, `stream_expires_ts`. | Max 200 entries. Atomic PID-suffixed tmp+rename. |
| **Art cache** | `~/.cache/flyplayer/art/` | `{fnv1a_hash:016x}_thumb.png` (46×46) + `{fnv1a_hash:016x}_cover.png` (216×216). | FNV-1a hash of art URL. Atomic tmp+rename writes. |

---

## 6. Hard Invariants & Guardrails (Do Not Break)

### Runtime & Dependency Constraints

- **Zero Mesa/OpenGL/tokio/wgpu.** Rendering is `renderer-software` via Slint + patched softbuffer SHM. No GPU drivers required.
- **Zero unapproved Cargo crates.** Only: `slint` (1.19), `serde`/`serde_json`, `ureq` (TLS-only), `image`, `libc`. All others come transitively. Never add async runtimes.
- **RSS ≤ 69 MB.** Verified at 69,028 kB. Any change must be re-measured with `measure_runs.py`.
- **Idle CPU = 0.00%.** Achieved via `mpv_set_wakeup_callback`. Never poll mpv in a timer loop.

### Vendored Patch

- **`softbuffer` Argb8888 patch must stay intact.** Both `new()` (line 102) and `resize()` (line 142) in `vendor/softbuffer/src/backends/wayland/buffer.rs` must use `wl_shm::Format::Argb8888`. Reverting to `Xrgb8888` breaks Wayland transparency.

### Legacy Boundary

- **Never edit `linux_baseline/`.** It is the unmodified Qt6/C++ reference used for RAM comparison.

### Share Code Invariants

- **`GP1:` must never serialize local filesystem paths.** Local tracks are encoded as `["", display_name, "", "", "", duration, "local", byte_size, fnv1a_fingerprint]`.
- **FNV-1a fingerprint must use the explicit constants** (`FNV_OFFSET_BASIS = 0xcbf29ce484222325`, `FNV_PRIME = 0x100000001b3`) in `local.rs`. Never use `std::collections::hash_map::DefaultHasher` — it is not stable across Rust versions.
- **Skip notice format is exact**: `"Did not transfer song: (<name>)---- because it was local"` — C++ client parses this string.

### JSON Schema Compatibility

- `favorites.json` and `playlists.json` must load both root-array and wrapped-object shapes (C++ interop). `Track` must accept `artUrl` as alias for `art_url` (serde `alias` attribute in `types.rs`).

### Model Delegation Rules

- Never use `google/gemini-3.8-flash` for code generation on this project.
- Use `DeepSeek-V4.1-Flash-1017` for pure-Rust module work.
- Use `google/gemini-4-hydrogen` with `invoke_subagent` fallback for UI/FFI integration work.

---

## 7. Build, Test & Benchmark Commands

```bash
# Unit tests (including Spotify playlist and album import parsing)
cargo test --manifest-path linux_rust/Cargo.toml

# Release build (creates linux/flyplayer + linux/flyplayer-linux symlink)
make -B -C linux

# RAM benchmark (target: Median S10 ≤ 69,028 kB)
python3 measure_runs.py linux/flyplayer

# Visual verification (Sway/Wayland compositor)
# Launch flyplayer on a Sway session, verify:
#   - Transparent glass shell composites over desktop
#   - Album art ambient tinting works
#   - Frosted grain texture visible at default 0.04 alpha
#   - Settings modal live-previews theme changes
linux/flyplayer
```

### Windows Release Workflow

`.github/workflows/release.yml` runs on `windows-latest` for manual dispatch and `v*` tag pushes. It installs stable Rust/MSVC, downloads the latest shinchiro mpv development archive (preferring non-v3 x86_64), extracts `libmpv-2.dll`/`mpv.def`, generates `mpv.lib`, and exports `MPV_LIB_DIR` plus the DLL directory on PATH before Cargo tests and the release build.

The existing `ilammy/msvc-dev-cmd@v1` step (`arch: x64`) exports the `vcvarsall.bat` environment, including Windows SDK `rc.exe` on PATH. No workflow change is needed for `build.rs` to embed the ICO into `flyplayer.exe`; Slint supplies the runtime window icon from the 64×64 PNG.

It bundles `flyplayer.exe`, `libmpv-2.dll`, latest `yt-dlp.exe`, `linux/config.config`, `update.ps1`, `Update-FlyPlayer.bat`, `version.txt` (tag name or commit SHA), and `WINDOWS_README.txt` into `FlyPlayer-windows-x86_64.zip`. Every run uploads an artifact; `v*` tags also create/update a GitHub Release with the ZIP. Optional `ffmpeg` on PATH enables MP4→MP3 export and TikTok MP3 transcoding. `README.md` documents the Windows quick install, manual release download, source build, and in-app/manual update paths.

### Maintenance Rule

> **When any file, schema, or callback changes**, update this `PROJECT_MAP.md` in the same session.
> Keep it ≤ 350 lines.
> Re-verify metrics only when build/runtime behavior changes.

### Documentation update — 2026-12-05

- `README.md` documents the Windows/Linux downloads, Rust/Wayland build, features, configuration, Discord setup, and GPL v3 license. `.gitignore` excludes legacy `linux/*.cpp`, `linux/*.h`, `linux/verify_all.py`, `linux/tests/`, and `/tests/` (root only); `linux/Makefile` builds Rust only.
- The README labels the user-supplied 56.08 MB Rust / 85.80 MB Qt6 comparison as reported; no raw measurement log was found. The recorded 56.62 MB result in §1 is retained. No release build or benchmark was run for these documentation changes.
- The header/Discord asset is `linux_rust/assets/flyplayer_icon.png`; it is now present alongside the 64×64 runtime PNG, ICO, and resource script (see §2).
- Windows `#[cfg(windows)]` shims and `.github/workflows/release.yml` are documented above. Local Linux `cargo test --manifest-path linux_rust/Cargo.toml` passed (94 tests); the Windows workflow was not run locally.

### Icon integration — 2026-12-07 · GPT-6.1 Sol

- Windows resource embedding and the Slint 64×64 runtime window icon are described in §2 and the Windows release workflow above. Cargo dependencies and Linux build-script behavior are unchanged.
- `cargo test --manifest-path linux_rust/Cargo.toml`: 103 passed, 0 failed, 0 warnings. `rustfmt --check linux_rust/build.rs` and `git diff --check` passed. Native Windows compilation was not run locally.
- `cargo build --release --manifest-path linux_rust/Cargo.toml` passed with 0 warnings. `python3 measure_runs.py --clean linux_rust/target/release/flyplayer` (3 runs): median S10 and peak VmHWM both 64,148 kB (62.64 MiB), below 69,028 kB. This measures the current working tree, including the pre-existing Spotify import edits.

> **FluidSlider & zero-alloc grain (v1.0.3):** live seek previews commit on release; cancellation restores the playback position.
> Grain reuses one 128×128 texture; opacity and grain previews adjust Slint properties without allocating a new grain texture.

### YouTube search fallback & zero-crate Shuffle — 2026-12-08

- **YouTube search fallback (`search.rs`):** When primary `ytsearch{end}:{query}` returns 0 tracks, retries normalized punctuation (`normalize_youtube_fallback_query`) and then YouTube Music search (`build_youtube_music_search_url`), while filtering non-playable `YoutubeTab`/`/browse/`/playlist entries and synthesizing `hqdefault.jpg` thumbnails when missing.
- **Shuffle (`types.rs`, `ui/app.slint`, `main.rs`):** Added zero-crate `ShuffleState` (SplitMix64 + Fisher-Yates over `order: Vec<usize>`), transport Shuffle toggle (`toggle-shuffle`, `shuffle-enabled`, `S` shortcut), Favorites header Shuffle button (`shuffle-favorites`), and per-playlist card Shuffle icon (`shuffle-playlist(int)`). `RepeatMode::One` replays current track, `RepeatMode::All` reshuffles without back-to-back repeat when `len > 1`, and `RepeatMode::Off` stops after one full cycle.
