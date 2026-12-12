# FlyPlayer — Project Map

> **Last verified:** 2026-12-12 · **FlyPlayer v1.2.0** · Paths, symbols, and callbacks checked against disk.

---

## 1. System Overview & Active vs. Legacy Boundaries

| Component | Location | Notes |
|---|---|---|
| **Active codebase** | `linux_rust/` | Rust + Slint + vendored `miniaudio.h` + on-demand `ffmpeg`. Single binary. |
| **Build output** | `linux/flyplayer` | Release binary copied from `linux_rust/target/release/flyplayer` |
| **Symlink** | `linux/flyplayer-linux` | Created by `make all` |
| **Release CI** | `.github/workflows/release.yml` | Manual dispatch or `v*` tags; builds Windows (`FlyPlayer-windows-x86_64.zip`), Linux (`FlyPlayer-linux-x86_64.tar.gz`), and Android (`FlyPlayer-android.apk`), and publishes all 3 on `v*` tags. |
| **Android port** | `android/` | Kotlin + Compose + Media3 APK port (originally contributed by [@idanknafo](https://github.com/idanknafo)); built in CI (`build-android`) and attached to [GitHub Releases](https://github.com/flyster67/FlyPlayer/releases). |
| **Vendored patch** | `linux_rust/vendor/softbuffer/` | `Cargo.toml` → `[patch.crates-io] softbuffer = { path = "vendor/softbuffer" }` |
| **Argb8888 patch file** | `linux_rust/vendor/softbuffer/src/backends/wayland/buffer.rs` | Lines 102, 142: `wl_shm::Format::Argb8888` (not `Xrgb8888`) — enables per-pixel alpha for Wayland transparency |
| **Legacy backup** | `linux_baseline/` | **DO NOT EDIT.** Qt6/C++ reference. No build targets. |
| **Benchmark script** | `measure_runs.py` | Python 3. 3 runs × 10 samples/sec, reports S3/S10/VmHWM medians. |

### Verified Metrics (do not re-run)

| Metric | Value |
|---|---|
| `cargo test` | 328 passed, 0 failed, 0 warnings (v1.1.2, 2026-12-12) |
| `make -B -C linux` | Clean release build, 0 warnings; `readelf -d` 5 `DT_NEEDED` (`libm.so.6`, `libfontconfig.so.1`, `libgcc_s.so.1`, `libc.so.6`, `ld-linux-x86-64.so.2`) |
| **v1.1.2 (Tier 2 pure-audio) clean-XDG RSS** | **26,612 kB (25.99 MiB)** median S10 (-31,156 kB / -53.9% vs v1.0.8); Private_Dirty **3,448 kB (3.37 MiB)**; Pss **15,291 kB (14.93 MiB)** |
| v1.0.8 (Batch 4, libmpv) clean-XDG RSS | 57,768 kB (56.41 MiB); Private_Dirty 15,552 kB (15.19 MiB); Pss 41,212 kB |
| Idle CPU | **0.00%** (lazy device init + `Condvar` tick thread + blocking `accept()` / `poll(-1)`; v1.1.2, 2026-12-12) |

---

## 2. Directory & Module Map

| Path | Core Responsibility | Key Public Types / Entry Points | Threading / Side Effects |
|---|---|---|---|
| `linux_rust/Cargo.toml` | Package manifest (`flyplayer 1.1.2`). Deps: slint 1.19 (software renderer, winit), serde/serde_json, ureq (TLS), image, libc. `[patch.crates-io]` redirects softbuffer. Release: `opt-level="z"`, `lto="thin"`, `codegen-units=1`, `strip=true`, `panic="abort"`. | — | — |
| `linux_rust/build.rs` | Compiles `vendor/miniaudio/miniaudio_shim.c` into static `miniaudio_shim` (`cc`/`ar` on Unix, `cl.exe`/`lib.exe` on Windows MSVC; zero Cargo crates) and `ui/app.slint`. On Windows only, runs MSVC `rc.exe` on `assets/flyplayer.rc` into `OUT_DIR/flyplayer.res`. | — | Build time only; zero `libmpv` linkage. |
| `linux_rust/src/main.rs` | App entry point. Creates `AppState`, wires all Slint callbacks, runs event loop, handles Up-Next queue, next-track pre-warming, Save to Local, Synced Lyrics drawer, GP1 QR modal, and Mini glass mode. | `fn main()`, `AppState`, `GLOBAL_STATE`, `make_search_callback()` | Single-threaded Slint event loop. Spawns worker threads via `std::thread` for search/local-scan/prefetch/prewarm/download/lyrics. `slint::invoke_from_event_loop` marshals results back. |
| `linux_rust/src/types.rs` | Shared domain types, zero-crate shuffle engine, Up-Next queue, playlist sort/filter helpers, and allocator trimming. | `SourceMode`, `RepeatMode`, `ShuffleState` (`peek_next_on_finish`), `UpNextQueue`, `PlaylistSortMode`, `sort_tracks()`, `matches_filter()`, `Track`, `Playlist`, `format_duration()`, `trim_allocator()` | `trim_allocator()` calls Linux `libc::malloc_trim(0)` to release unused allocator memory after transient work; no-op on other platforms. Domain types perform no I/O. |
| `linux_rust/src/audio_engine.rs` | Pure-audio playback coordinator uniting `audio_miniaudio` (native MP3/FLAC/WAV) and `audio_ffmpeg` (HTTP/MP4/M4A/OGG/OPUS); 3-tier 403 recovery: cached/InnerTube → fresh yt-dlp → piped `yt-dlp -o - \| ffmpeg`. | `AudioEngine` (`new`, `play`, `play_with_cached`, `toggle_play_pause`, `set_paused`, `resolve_file_loaded_autoplay`, `stop`, `seek_absolute`, `seek_relative`, `set_volume`, `cycle_repeat`, `drain_events`), `AudioUpdate` enum, `AudioUpdate::CacheInvalidated` | Lazy `miniaudio` + 128 KiB `Condvar` tick thread (`0.00%` idle CPU); `autoplay_on_load` mid-load pause guard; generation-cancelled `fp-loader` + `trim_allocator()` on stop/EOF. |
| `linux_rust/src/audio_miniaudio.rs` | Safe RAII wrapper around `vendor/miniaudio/miniaudio_shim.c` (`miniaudio.h` v0.11.26, runtime `dlopen`, 48 kHz stereo `f32`, 256 KiB `ma_pcm_rb`). | `AudioEngine`, `SAMPLE_RATE`, `CHANNELS`, `PCM_RING_FRAMES` | Audio callback sets atomic `eof_pending` flag only; zero `DT_NEEDED` audio daemon libs. |
| `linux_rust/src/audio_ffmpeg.rs` | On-demand `ffmpeg` PCM streamer (`-f f32le -ac 2 -ar 48000 pipe:1`) + `ffprobe`/stderr duration probe. | `FfmpegPcmStream` (`spawn_with_headers`, `spawn_ytdlp_piped_ffmpeg`), `StreamHeaders`, `StreamError`, `is_native_miniaudio_ext`, `needs_ytdlp_resolve`, `build_ffmpeg_args`, `classify_ffmpeg_error` | 128 KiB reader thread with backpressure, `"No audio stream in file"` detection, instant PID kill + reap, `CREATE_NO_WINDOW`. |
| `linux_rust/src/search.rs` | Direct YouTube InnerTube search + `/player` stream fast path, `ytInitialData` HTML fallback, streaming yt-dlp fallback, and cancellable stream URL resolution. | `SearchManager` (`search`, `load_more`, `cancel`, `http_agent`), `SearchEvent`, `ResolvedStream`, `try_resolve_youtube_innertube()`, `parse_ytdlp_print_line()`, `normalize_cache_query()`, `is_rtl_text()`, `is_rtl_track()`, `resolve_stream_url()`, `resolve_stream_url_cancellable()`, `resolve_playlist_url()`, `parse_track_json()` | Worker threads; `AtomicU64` cancellation. Lazy shared `OnceLock<ureq::Agent>` initializes on first direct search/lyrics fetch. `PageLruCache` (25 entries). |
| `linux_rust/src/cache.rs` | Persistent recent/played mix cache, instant startup tracks, and single-slot generation-cancelled next-track pre-warming. | `TrackCache`, `TrackCache::invalidate()`, `CachedTrack`, `PrewarmManager`, `select_next_prewarm_track()`, `is_remote_stream_track()` | JSONL file I/O. Max 200 entries (`MAX_ENTRIES`). Stream URL TTL: `STREAM_URL_TTL_SECS` (2h). `PrewarmManager` spawns 128 KiB thread, cancels stale PIDs, calls `trim_allocator()`. |
| `linux_rust/src/config.rs` | INI config loading/saving/polling. Volume persistence. | `AppConfig` (`local_folders`, `slider_center_out`), `BackgroundMode`, `ConfigWatcher`, `parse_hex_rgb()`, `load_volume()`/`save_volume()` | Atomic tmp+rename save. Backward-compatible `local_folder` single key + pipe-delimited `local_folders`. `ConfigWatcher` checks mtime on focus. |
| `linux_rust/src/download.rs` | Single-slot background "Save to Local" downloader via `yt-dlp` + optional `ffmpeg`. | `SaveToLocalManager` (`new`, `start`, `cancel`, `is_busy`) | Atomic staging in `<target_dir>/.flyplayer-dl-staging`, `fs::rename`, `hide_window` on Windows, `trim_allocator()` on finish. |
| `linux_rust/src/local_tags.rs` | Pure-Rust zero-crate streaming embedded tag & lazy cover art parser. | `LocalTags`, `read_local_tags()`, `extract_cover_bytes()` | Bounded header reads only (ID3v2.2/2.3/2.4, FLAC `VORBIS_COMMENT`/`PICTURE`, MP4/M4A `moov.udta.meta.ilst`, skipping `mdat`); cover read capped at 8 MiB on demand. |
| `linux_rust/src/local_tag_write.rs` | On-demand `ffmpeg` metadata & cover art writer with atomic temp+rename replacement. | `EditableTags`, `is_supported_tag_ext()`, `read_editable_tags()`, `write_local_metadata()` | Supports MP3/FLAC/M4A/MP4/OGG/OPUS (OGG/OPUS reject cover art); writes hidden adjacent temp file, validates non-empty output, atomic `fs::rename`, `trim_allocator()`. |
| `linux_rust/src/stats.rs` | Zero-timer local listening statistics & Mini-Wrapped aggregator. | `ActivePlayTracker`, `WrappedSummary`, `WrappedTrack`, `WrappedArtist`, `load_wrapped_summary()`, `reset_stats()`, `default_stats_path()` | Piggybacks on `AudioUpdate` playback events (counts play at 30s or 50% EOF on short tracks, ignores seeks); atomic `stats.json` writes with `Mutex` lock. |
| `linux_rust/src/lyrics.rs` | LRCLIB synced lyrics fetcher and `[mm:ss.xx]` LRC parser. | `LyricLine`, `LyricsResult`, `parse_lrc()`, `parse_plain_lyrics()`, `active_line_index()`, `clean_track_metadata()`, `fetch_lyrics()` | Shares `SearchManager`'s lazy `OnceLock<ureq::Agent>`, 256 KiB cap, RTL detection per line, calls `trim_allocator()`. |
| `linux_rust/src/qr.rs` | Pure-Rust zero-crate ISO/IEC 18004 QR code matrix + RGBA encoder (V1–V28 Level L). | `MAX_QR_CHARS` (1500), `QrRgba`, `encode_qr_matrix()`, `encode_qr_rgba()` | On-demand only while `show-share-modal` is open; cleared + `trim_allocator()` on close. |
| `linux_rust/src/discord_rpc.rs` | Zero-crate Linux Unix-socket Discord Rich Presence IPC client. | `DiscordRpc` (`from_config`, `update`, `state`, `is_connected`, `shutdown`), `PlaybackSnapshot`, `STATE_OFF`/`STATE_WAITING`/`STATE_CONNECTED` | Optional 128 KB worker thread spawned when `discord_rpc` is enabled. Empty/whitespace `discord_client_id` falls back to built-in `DEFAULT_DISCORD_CLIENT_ID` (`1578586205388284147`); custom override optional. 500ms debounce, 5s→30s→60s backoff while playing, `AtomicU8` state, clean `CLOSE` on drop/exit. |
| `linux_rust/src/remote.rs` | Unix-socket CLI remote (`--toggle\|--play\|--pause\|--next\|--prev\|--stop\|--status`). | `MediaCommand`, `RemoteRequest`, `CliAction`, `RemoteStatus`, `RemoteServer`, `parse_cli_args()`, `run_cli_remote()` | Linux binds `$XDG_RUNTIME_DIR/flyplayer.sock` (fallback `/tmp/flyplayer-<uid>.sock`), cleans stale sockets, 128 KiB thread with blocking `accept()`. Non-Linux stub. |
| `linux_rust/src/mpris.rs` | Pure-Rust zero-crate Linux MPRIS2 D-Bus client over `UnixStream`. | `MprisSnapshot`, `MprisHandle` (`start`, `update`, `set_position_us`, `shutdown`) | 128 KiB thread using `libc::poll(-1)` on D-Bus + wake pipe (`0.00%` idle CPU); `AtomicI64` position; no `libdbus-1`/`libsystemd`. Non-Linux no-op stub. |
| `linux_rust/src/smtc.rs` | Zero-crate Windows System Media Transport Controls (SMTC) integration. | `SmtcSnapshot`, `SmtcHandle` (`start`, `update`, `shutdown`) | Dynamically loads `combase.dll`/`user32.dll` on Windows; fails silently if headless/unavailable. Non-Windows no-op stub. |
| `linux_rust/src/updater.rs` | GitHub latest-release check and numeric version comparison; current version comes from Cargo. | `CURRENT_VERSION`, `UpdateCheckResult`, `parse_semver()`, `is_newer_version()`, `parse_latest_release_json()`, `check_latest()`, `launch_windows_updater()` (Windows), `open_linux_update_hint()` (Linux) | `main.rs` checks on a worker thread and marshals results to Slint. `ureq` timeout 8s, response cap 256 KB. Windows launches bundled `update.ps1` with wait/relaunch options; Linux opens the release page and displays the update-script hint. |
| `linux_rust/assets/` | Source `flyplayer_icon.png` (2048×2048), runtime `flyplayer_icon_64.png` (64×64), Windows `flyplayer_icon.ico`, and resource script `flyplayer.rc`. | — | Slint uses the 64×64 PNG for the window icon (16 KiB decoded RGBA before backend copies); the large source PNG is not loaded for it. |
| `linux_rust/src/storage.rs` | Local persistence for favorites and playlists. | `Storage`, `AddTrackStatus` (`add_track_to_playlist_checked`, `move_track_in_playlist`, `toggle_favorite`, `update_local_track_metadata`, etc.) | JSON file I/O via atomic tmp+rename. Dedup guard on playlist add; immediate persistence on track reorder. Loads both root-array and wrapped JSON shapes. |
| `linux_rust/src/art.rs` | Lazy-spawned async album art downloader/extractor, resizer, ambient color extractor, and disk/memory LRU cache. | `ArtManager` (`new`, `get_cached`, `request`, `request_cover`, `invalidate`), `ArtResult` (46×46 thumb, 216×216 cover, ambient_rgb) | 2 worker threads (256 KiB stack) lazy-spawned on first `enqueue()`. Supports HTTP(S) and `local-art://` embedded covers. Disk cache + 48-entry memory LRU. |
| `linux_rust/src/playlist_share.rs` | `GP1:` share code encode/decode. Clipboard (`wl-copy`). Import extraction (share code / Spotify playlist or album / URL / JSON fallback). | `encode_playlist()`, `decode_share_code()`, `extract_from_text()` → `ExtractedPlaylist`, `resolve_decoded_playlist()`, `SharedEntry` (Remote/Local), `DecodedPlaylist`, `ResolvedImport`, `copy_to_clipboard()` | URL-safe Base64 (no `=` padding, `-_` alphabet). Local tracks serialized as `["", display_name, "", "", "", duration, "local", byte_size, fingerprint]` — **never exposes filesystem paths**. Max code 256 KB, decoded 512 KB. `wl-copy` via `stdin` pipe. |
| `linux_rust/src/spotify_port.rs` | Zero-auth Spotify playlist and album porting: URL/URI resource parser, `__NEXT_DATA__` embed extractor, 2-stage YouTube→SoundCloud scored matcher. | `extract_spotify_resource()`, `extract_spotify_playlist_id()`, `fetch_spotify_playlist()`, `parse_spotify_embed_html()`, `parse_spotify_embed_html_for_kind()`, `score_candidate()`, `match_spotify_track_with()`, `port_spotify_playlist()`, `unique_playlist_name()`, `PortResult`, `SpotifyResource`, `SpotifyResourceKind`, `SpotifyTrack`, `SpotifyPlaylistData` | `ureq` playlist/album embed fetch (10s timeout, 4 MB cap); album imports use `Album — Artist` naming and fall back to the primary album artist for matching. 3-worker `std::thread::scope` pool (`CONCURRENCY = 3`, 150ms stagger), preserves track order, `AtomicBool` cancel flag, `yt-dlp --flat-playlist -j` search. |
| `linux_rust/src/local.rs` | Local file scanning, folder/image picker dialogs, FNV-1a fingerprinting, byte-preserving rename. | `scan_folder()`, `track_from_local_path()`, `rename_local_file()`, `sanitize_track_title()`, `compute_file_fingerprint()`, `LocalIndex` | Recursive `fs::read_dir` scan. Audio exts: mp3/m4a/mp4/flac/wav/ogg/opus. `fnv1a_64` fingerprint (≤192 KB full, >192 KB 3×64 KB windows + size). |
| `linux_rust/src/mp4_extract.rs` | Single-slot background MP4→MP3 extractor via `ffmpeg`. | `Mp4Extractor` (`new`, `start`, `is_busy`), `part_and_final_paths()`, `extract_mp3_with_bin()` | `concurrency = 1`. Writes `.<stem>.mp3.part` in same dir, atomic `rename(2)` to `<stem>.mp3`. |
| `linux_rust/src/tiktok.rs` | 2-tier TikTok audio importer, URL matcher, self-healing `tiktok_index.json` dedup cache. | `TiktokManager` (`new`, `start_extract`, `cancel`), `TiktokIndex`, `TiktokExtractOutcome`, `is_tiktok_url()`, `extract_tiktok_url()` | Tier 1 `yt-dlp` (`--paths temp:<tiktok_dir>/.staging`); Tier 2 `ureq` + `serde_json` (`tikwm` API, 5s timeout, 15 MB cap) + optional `ffmpeg`. |
| `linux_rust/ui/app.slint` | Full UI declaration; `AppWindow.icon` loads `../assets/flyplayer_icon_64.png` via `@image-url`. | `TrackItem`, `PlaylistCardItem`, `LyricLineItem`, `Theme`, `AppWindow` | Unified glass shell; all overlays/drawers (`show-queue-overlay`, `show-lyrics-drawer`, modals) and `mini-mode` are strictly `if`-gated for zero passive RAM. |
| `linux_rust/ui/fluid-slider.slint` | Custom Slint slider component. | `FluidSlider` (`center-out`, 70ms click-jump easing + 1:1 live drag) | `center-out` defaults to `false` (classic left-to-right fill); opt-in in Settings. |
| `linux_rust/vendor/softbuffer/src/backends/wayland/buffer.rs` | Vendored Wayland SHM buffer. Patched to use `Argb8888` format for per-pixel alpha compositing. | `WaylandBuffer` (`new`, `resize`, `attach`, `released`, `mapped_mut`), `create_memfile()` | Wayland `wl_shm_pool`. `memfd_create` + `MmapMut`. `AtomicBool` release tracking. Pool grows to next power-of-2. |
| `linux/Makefile` | Build & install orchestration (`PREFIX ?= $(HOME)/.local`). | Targets: `all`, `install`, `uninstall`, `clean`, `test` | Builds release binary, copies `flyplayer` + `flyplayer-linux` symlink; `install` installs bin, `.desktop`, and 256×256 icon. |
| `linux/flyplayer.desktop` | FreeDesktop application entry. | `Exec=flyplayer`, `Icon=flyplayer`, `StartupWMClass=flyplayer` | Installed to `$(PREFIX)/share/applications/flyplayer.desktop`. |
| `scripts/install.sh` | Portable POSIX `sh` Linux release tarball installer. | `./install.sh` | Installs `flyplayer`, symlink, `.desktop`, icon under `~/.local`, and copies default `config.config` only if absent. |
| `linux/config.config` | Default config file (plain-text INI). | Keys: `opacity`, `background_mode`, `wallpaper_path`, `bg_hex`, `card_hex`, `border_hex`, `accent_hex`, `frosted_grain`, `startup_prefetch_count`, `tiktok_dir`, `tiktok_fallback_api`, `discord_rpc`, `discord_rpc_show_song`, `discord_client_id`, `discord_rpc_icon_key` | — |
| `scripts/install.ps1` | Windows quick install from the latest GitHub Release ZIP. | 1-line PowerShell install command in `README.md` | Installs to `%LOCALAPPDATA%/FlyPlayer`, preserves existing `config.config`, creates a Start menu shortcut, and launches the app. |
| `scripts/update.ps1` | Windows updater for an existing installation. | `-WaitPid`, `-InstallDir`, `-Relaunch` | Downloads and stages the latest release, replaces app files, preserves existing `config.config`, updates `version.txt`, and optionally relaunches. |
| `scripts/Update-FlyPlayer.bat` | Windows manual update entry point. | Double-click from the installation folder | Runs adjacent `update.ps1` with `-Relaunch`. |
| `scripts/update.sh` | Linux source-checkout updater. | `./scripts/update.sh` | Runs `git pull --ff-only` and `make -B -C linux` from the repository root. |
| `android/` | Kotlin + Jetpack Compose + Media3 1.5.1 + NewPipeExtractor v0.27.1 + ZXing + CameraX Android port (`versionCode 2`, `1.2.0`). | `data/` (`Online.kt`, `RtlText.kt`, `ShareCode.kt`, `ImportText.kt`, `QrCodec.kt`, `Lyrics.kt`, `Stats.kt`, `Library.kt`, `SpotifyPort.kt`), `playback/` (`PlaybackService.kt`, `PlaybackQueue.kt`, `ResolvingMediaSource.kt`), `ui/` (`FlyApp.kt`, `Glass.kt`, `PlayerViewModel.kt`, `QrScannerModal.kt`), `test/` (`ParityUnitTest.kt`, `ScreenshotTest.kt`, `OnlineLiveTest.kt`) | Direct InnerTube search/`ANDROID_VR`→`IOS` player + NewPipe fallback, 403 single-retry recovery, pre-warm, Fisher-Yates shuffle, Up-Next queue, LRCLIB synced lyrics, `GP1:` + QR encode/CameraX scan, Mini-Wrapped `stats.json`, lazy local metadata overrides, and RTL support. `.gitignore` excludes build outputs/APKs/keystores; `android/screenshots/` tracked. |
| `measure_runs.py` | RAM benchmark harness. | `run_single()`, `main()` | Spawns binary, samples `/proc/{pid}/status` (VmRSS/VmHWM) every 1s for 10s, 3 runs, reports medians. |

---

## 3. Runtime Architecture & Data Flows

### Wayland Transparency & Glass Rendering

- **`Argb8888`** format in vendored `softbuffer/src/backends/wayland/buffer.rs` (lines 102, 142) enables per-pixel alpha.
- **`BackgroundMode`** enum (`config.rs`): `Transparent` (0, desktop shows through), `Wallpaper` (1, image behind glass), `Color` (2, solid `bg_hex`).
- Glass stack in `app.slint` (line 478–526): optional wallpaper image → `bg_color.with-alpha(opacity)` tint → `ambient_color` radial gradient (album-art derived) → procedural frosted grain (128×128 deterministic PRNG texture, `generate_frosted_grain_image()` in `main.rs`) → specular rim border (3-stop linear gradient).
- **`apply_theme()`** (`main.rs:112`) pushes `AppConfig` values + ambient RGB to the `Theme` global.

### Pure-Audio Playback Lifecycle (`audio_engine.rs`)

1. `AudioEngine::new(on_wakeup)` stores the wakeup callback without touching audio hardware or spawning threads (**0.00% idle CPU**, **25.72 MiB** RSS).
2. First `play(url)` lazily initializes `audio_miniaudio::AudioEngine` (`fp_ma_init()`, runtime `dlopen` of Pulse/PipeWire/ALSA) and a 128 KiB `Condvar` tick thread (sleeps infinitely when paused/stopped; ticks every 200ms only while playing).
3. Local `.mp3`/`.flac`/`.wav` files load into `ma_decoder` (0 ms seek, zero subprocesses). Remote URLs and `.mp4`/`.m4a`/`.ogg`/`.opus` route through `yt-dlp -f bestaudio/best -g` (if needed) + `FfmpegPcmStream` into the 256 KiB `ma_pcm_rb` ring buffer; video-only `.mp4`s emit `"No audio stream in file"`.
4. `play()` sets `autoplay_on_load = true`; on `FileLoaded`, `resolve_file_loaded_autoplay()` starts playback only if the user did not pause mid-load (**mid-load pause guard**).
5. On `TrackFinished`: `RepeatMode::One` replays current track; `RepeatMode::All` wraps around queue; `RepeatMode::Off` advances or stops. `trim_allocator()` releases transient heap on stop/EOF.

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
| `Theme` | `opacity`, `bg-mode` (0/1/2), `has-wallpaper`, `wallpaper-image`, `bg-color`, `card-color`, `border-color`, `accent-color`, `ambient-color`, `grain-alpha`, `grain-image`, `slider-center-out` |

### Structs

| Struct | Fields |
|---|---|
| `TrackItem` | `id`, `title`, `artist`, `duration-str`, `source`, `has-art`, `art` (image), `is-favorite`, `is-mp4`, `can-rename`, `is-rtl` |
| `PlaylistCardItem` | `id`, `name`, `count`, `expanded`, `sort-label`, `can-reorder`, `tracks: [TrackItem]` |
| `LyricLineItem` | `text`, `is-rtl` |
| `StatsTrackItem` | `rank`, `title`, `artist`, `plays-str`, `is-rtl` |
| `StatsArtistItem` | `rank`, `name`, `plays-str`, `is-rtl` |

### Key AppWindow Properties (bound in `main.rs`)

- **Source/search**: `active-source` (0–4), `search-query`, `search-is-rtl`, `status-text`, `status-is-error`, `show-retry`, `show-load-more`, `is-loading`
- **Track list**: `tracks: [TrackItem]`, `selected-index`, `playing-index`
- **Now playing**: `current-title`, `current-artist`, `current-has-art`, `current-art`, `current-is-fav`, `is-playing`, `repeat-label`, `shuffle-enabled`, `position-sec/str`, `duration-sec/str`, `volume`, `seek-dragging` (guards seek previews from playback ticks)
- **Playlists**: `playlist-names: [string]`, `playlist-cards: [PlaylistCardItem]`, `active-playlist-index`, `selected-playlist-index`, `selected-playlist-track-index`, `playing-playlist-index`, `show-playlist-picker`, `picker-track-index`, `picker-playlist-index`
- **Modals**: `show-settings-modal`, `cfg-opacity/bg-mode/wallpaper-path/bg-hex/card-hex/border-hex/accent-hex/frosted-grain/prefetch-count` + `cfg-*-preview` colors + `cfg-discord-rpc`, `cfg-discord-rpc-show-song`, `cfg-discord-client-id`, `cfg-discord-rpc-status`; `show-name-modal`, `modal-is-rename`, `rename-track-mode`, `rename-track-index`, `modal-input`; `show-delete-modal`, `delete-track-index`, `delete-track-title`; `show-share-modal`, `share-is-import`, `share-text`, `share-status`, `spotify-porting`, `spotify-port-progress`; `show-spotify-done-modal`, `spotify-done-summary`, `spotify-done-note`, `spotify-failed-tracks`; `show-tiktok-modal`, `tiktok-modal-state`, `tiktok-url-input`, `tiktok-status`, `tiktok-ready-title`, `tiktok-already-in-library`; `mp4-extracting`; `show-stats-modal` (`stats-total-plays`, `stats-total-time`, `stats-top-tracks`, `stats-top-artists`, `stats-confirm-reset`); `show-tag-editor-modal` (`tag-editor-path`, `tag-editor-title`, `tag-editor-artist`, `tag-editor-album`, `tag-editor-has-cover`, `tag-editor-cover-image`, `tag-editor-cover-path`, `tag-editor-saving`, `tag-editor-status`)
- **Settings updates**: `updater-current-version`, `updater-status-text`, `updater-checking`, `updater-has-update`

### RTL Alignment

- `search::is_rtl_text()` detects the first strong directional character, including Hebrew and Arabic ranges, while skipping neutral punctuation, digits, and emoji.
- `search::is_rtl_track()` checks the title, then the artist when the title is neutral. `main.rs` sets `TrackItem.is-rtl` and `AppWindow.search-is-rtl`; Slint uses these flags for right-to-left alignment in the search bar and track title/artist rows.

### Callbacks (all wired in `main.rs`)

| Category | Callbacks |
|---|---|
| Window | `drag-window`, `minimize-window`, `maximize-window`, `close-window`, `toggle-mini-mode` |
| Navigation | `source-selected(int)`, `search-changed(string)`, `search-submitted(string)`, `retry-search`, `load-more`, `browse-local` |
| Tracks | `track-activated(int)`, `track-fav-toggled(int)`, `extract-mp3(int)`, `queue-track(int)`, `save-track-to-local(int)`, `save-current-to-local`, `open-rename-track(int)`, `rename-local-track(int,string)`, `open-delete-track(int)`, `confirm-delete-local-track(int)`, `open-tag-editor(int)`, `tag-editor-choose-cover()`, `save-tag-editor()`, `close-tag-editor()` |
| Stats | `open-stats-modal()`, `close-stats-modal()`, `reset-stats()` |
| Queue / Lyrics | `toggle-queue-overlay`, `close-queue-overlay`, `up-next-move(int,int)`, `up-next-remove(int)`, `up-next-clear`, `up-next-activate(int)`, `toggle-lyrics`, `close-lyrics` |
| TikTok | `tiktok-paste-clipboard`, `tiktok-start-extract(string)`, `tiktok-cancel-extract`, `tiktok-play-now(string)`, `tiktok-finish-ready(string)` |
| Playlists | `playlist-toggle-expanded(int)`, `playlist-track-activated(int,int)`, `playlist-track-fav-toggled(int,int)`, `playlist-track-remove(int,int)`, `playlist-queue-track(int,int)`, `playlist-save-track-to-local(int,int)`, `playlist-track-move(int,int,int)`, `playlist-cycle-sort(int)` |
| Transport | `play-pause`, `prev-track`, `next-track`, `cycle-repeat`, `toggle-shuffle`, `shuffle-favorites`, `shuffle-playlist(int)`, `toggle-current-fav`, `seek-preview(float)`, `seek-to(float)`, `cancel-seek()`, `volume-changed(float)` |
| Playlist CRUD | `new-playlist(string)`, `rename-playlist(int,string)`, `delete-playlist(int)`, `assign-to-playlist(int,int,int)`, `share-playlist(int)`, `copy-share-code(string)`, `import-playlist(string)`, `close-share-modal`, `cancel-spotify-port()` |
| Keyboard | `key-shortcut(string)` — `"seek_back"` (−5s), `"seek_fwd"` (+5s); Space=play-pause, R=cycle-repeat, S=toggle-shuffle, Q=queue, L=lyrics, M=mini-mode, Return=activate selected, Escape=close modals |
| Settings | `open-settings`, `preview-settings`, `save-settings`, `cancel-settings`, `browse-wallpaper`, `check-updates`, `apply-update`, `settings-add-local-folder`, `settings-remove-local-folder(int)` |

### Slint Components (internal)

| Component | Purpose |
|---|---|
| `GlassButton` | Reusable glass-effect button with `active`, `enabled`, `clicked` |
| `FluidSlider` | Seek / volume / settings slider from `ui/fluid-slider.slint`: live-drag with `value`, `maximum`, `center-out`, 70ms click-jump easing, `dragging`, `moved(float)`, `released(float)`, `cancelled()`. |
| `TrackRow` | Single track row with art, title, artist, duration, fav/remove buttons |
| `ColorHexRow` | Settings modal hex color editor with live preview |

---

## 5. On-Disk Files & Schemas

| File | Path | Format | Notes |
|---|---|---|---|
| **Config** | `linux/config.config` or `~/.config/flyplayer/config.config` | Plain-text INI (`key = value`). `#`/`;` comments. | Search order: `./config.config` → `./linux/config.config` → exe dir → XDG. Keys include `local_folder` / `local_folders` (pipe-delimited) and `slider_center_out` (`false` = classic, `true` = center-out). `opacity` 0.0–1.0, `frosted_grain` 0.0–0.25, `startup_prefetch_count` 0–10. |
| **Volume** | `~/.config/flyplayer/volume` | Single float `0.01..1.0` + newline. | Atomic tmp+rename. Missing/malformed → `1.0`. |
| **Favorites** | `~/.config/flyplayer/favorites.json` | JSON: root array `[Track, ...]` or wrapped `{"favorites":[…]}` / `{"tracks":[…]}`. | C++ compat: accepts both shapes on load, saves as root array. `Track` has `artUrl` alias for `art_url`. |
| **Playlists** | `~/.config/flyplayer/playlists.json` | JSON: root array `[Playlist, ...]` or wrapped `{"playlists":[…]}`. | C++ compat: same dual-shape loading. Each `Playlist` has `id`, `name`, `tracks: [Track]`. |
| **Recent cache** | `~/.config/flyplayer/recent_cache.jsonl` | Newline-delimited JSON. Each line: `CachedTrack` with fields: `track`, `last_query`, `last_used_ts`, `play_count`, `stream_url`, `stream_expires_ts`. | Max 200 entries. Atomic PID-suffixed tmp+rename. |
| **Stats** | `~/.config/flyplayer/stats.json` | JSON: `{version, total_plays, total_seconds, tracks: {key: {title, artist, source, plays, total_seconds}}, artists: {name: {plays, total_seconds}}}`. | Atomic tmp+rename writes; `trim_allocator()` on modal close/reset. |
| **Art cache** | `~/.cache/flyplayer/art/` | `{fnv1a_hash:016x}_thumb.png` (46×46) + `{fnv1a_hash:016x}_cover.png` (216×216). | FNV-1a hash of art URL. Atomic tmp+rename writes. |

---

## 6. Hard Invariants & Guardrails (Do Not Break)

### Runtime & Dependency Constraints

- **Zero Mesa/OpenGL/tokio/wgpu.** Rendering is `renderer-software` via Slint + patched softbuffer SHM. No GPU drivers required.
- **Zero unapproved Cargo crates.** Only: `slint` (1.19), `serde`/`serde_json`, `ureq` (TLS-only), `image`, `libc`. All others come transitively. Never add async runtimes.
- **RSS ≤ 35 MB.** Verified at 26,336 kB (25.72 MiB) clean-XDG. Any change must be re-measured with `measure_runs.py`.
- **Idle CPU = 0.00%.** Achieved via lazy audio device init + `Condvar` tick thread (never poll while paused/stopped).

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

### Release v1.2.0 — 2026-12-12

- **Android Full Desktop Parity & Automated CI:** Upgraded `android/` in place (originally contributed by [@idanknafo](https://github.com/idanknafo)): fast InnerTube search + `ANDROID_VR`→`IOS` `/player` stream resolution + 403 recovery + next-track pre-warm, Hebrew/Arabic RTL alignment, Fisher-Yates shuffle, Up-Next queue, LRCLIB synced lyrics, `GP1:` QR code generation & CameraX scanning, Mini-Wrapped `stats.json`, playlist reorder/sort/dedup, live filtering, lazy local metadata editor, refreshed launcher icons, and `build-android` job in `.github/workflows/release.yml` outputting `FlyPlayer-android.apk`.

### Release v1.1.1 — 2026-12-12

- **YouTube 403 elimination & stream-start latency reduction:** InnerTube `/player` fast path (`ANDROID_VR`/`IOS`, ~254 ms resolve + ~139 ms first PCM = ~393 ms total, 0x 403), `yt-dlp --print %(http_headers)j` + `ffmpeg -user_agent/-headers`, and 3-tier 403 recovery (cached/InnerTube → fresh yt-dlp → piped fallback: `yt-dlp -o - | ffmpeg -i pipe:0`).
- **Verified:** **288 tests passing (0 failed, 0 warnings)**; `make -B -C linux` 0 warnings; clean-XDG Run 3 RSS **26,504 kB (25.88 MiB)**, `Private_Dirty` **3,444–3,536 kB (3.36–3.45 MiB)**, **0.00%** idle CPU; same 5 `DT_NEEDED` libs (`libm.so.6`, `libfontconfig.so.1`, `libgcc_s.so.1`, `libc.so.6`, `ld-linux-x86-64.so.2`).

### Release v1.1.0 — 2026-12-12

- **Tier 2 Pure-Audio Engine (Zero `libmpv`):** Replaced `libmpv` with vendored `miniaudio.h` (v0.11.26, runtime `dlopen`, native MP3/FLAC/WAV decoding) + on-demand `ffmpeg` PCM streamer (`audio_ffmpeg.rs`) and lazy `AudioEngine` (`audio_engine.rs`). Windows CI now bundles `ffmpeg.exe` instead of `libmpv-2.dll`; Linux `DT_NEEDED` has zero `libmpv`/`libplacebo`/`libglslang`/`libdbus-1`/`libsystemd`/`libpipewire`/`libasound`.
- **Verified:** Clean-XDG RSS dropped **57,768 kB → 26,336 kB (25.72 MiB)** (`-54.4%`), `Private_Dirty` **3,508 kB (3.43 MiB)**, `Pss` **10,360 kB (10.12 MiB)**, `0.00%` idle CPU, **264 tests passing (0 warnings)**.

### Release v1.0.8 — 2026-12-12

- **Batch 3 (OS/Wayland Integration & Packaging):** Unix-socket CLI remote (`remote.rs`, `--toggle|--play|--pause|--next|--prev|--stop|--status`), pure-Rust zero-crate Linux MPRIS2 over `UnixStream` (`mpris.rs`, zero `libdbus-1`/`libsystemd`), zero-crate Windows SMTC (`smtc.rs`), `linux/flyplayer.desktop`, `Makefile` `install`/`uninstall`, `scripts/install.sh`, and Linux x86_64 release tarball (`FlyPlayer-linux-x86_64.tar.gz`) in `.github/workflows/release.yml`.
- **Batch 4 (RAM-Surfing Pass):** Pruned 4 unused mpv builtin LuaJIT VMs + config/input bindings (`mpv_ffi.rs`), added Linux glibc `mallopt` tuning and lazy frosted-grain texture generation (`main.rs`). Clean-XDG RSS dropped **59,372 kB → 57,768 kB (56.41 MiB)** (`-1,604 kB`), `Private_Dirty` **15,552 kB (15.19 MiB)**, `0.00%` idle CPU, **238 tests passing (0 warnings)**.

### Release v1.0.7 — 2026-12-12

- **Batch 1:** Next-track stream pre-warming (`PrewarmManager`), ephemeral Up-Next queue (`Q` overlay), one-click Save to Local (`download.rs`), multiple Local folders (`local_folders` + `local_folder` compat), zero-crate ID3v2/FLAC/MP4 embedded tags & lazy cover art (`local_tags.rs` + `local-art://`), live client-side filtering (Favorites/Local/Playlists), playlist track reorder/sort/dedup, and `FluidSlider` 70ms click-jump easing + `slider_center_out` toggle.
- **Batch 2:** Zero-passive-RAM Synced Lyrics drawer (`lyrics.rs`, `L` shortcut), pure-Rust `GP1:` QR code encoder (`qr.rs`, `<= 1,500` chars), and Mini/Compact glass pill mode (`M` shortcut).
- **Verified:** `cargo test` 211 passed, 0 failed, 0 warnings; `make -B -C linux` 0 warnings; clean-XDG RSS **59,228 kB (57.84 MiB)** (-500 kB vs. freshly rebuilt v1.0.6 **59,728 kB / 58.33 MiB**); idle CPU **0.00%**.
