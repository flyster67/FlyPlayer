# FlyPlayer — Project Map

> **FlyPlayer v1.7.2** · Desktop/Android 1.7.2 (`versionCode 18`) · Updated 2026-12-31

---

## 1. System Overview & Active vs. Legacy Boundaries

| Component | Location | Notes |
|---|---|---|
| **Active codebase** | `linux_rust/` | Rust + Slint + vendored `miniaudio.h` + on-demand `ffmpeg`. Single binary. |
| **Build output** | `linux/flyplayer` | Release binary copied from `linux_rust/target/release/flyplayer` |
| **Symlink** | `linux/flyplayer-linux` | Created by `make all` |
| **Release CI** | `.github/workflows/release.yml` | Manual dispatch or `v*` tags; builds Windows (`FlyPlayer-windows-x86_64.zip`), Linux (`FlyPlayer-linux-x86_64.tar.gz`), and Android (`FlyPlayer-android.apk`), and publishes all 3 on `v*` tags. Tagged APKs must match the configured Android signing certificate. |
| **Android port** | `android/` | Kotlin + Compose + Media3 APK port (originally contributed by [@idanknafo](https://github.com/idanknafo)); built in CI (`build-android`) and attached to [GitHub Releases](https://github.com/flyster67/FlyPlayer/releases). |
| **Vendored patch** | `linux_rust/vendor/softbuffer/` | `Cargo.toml` → `[patch.crates-io] softbuffer = { path = "vendor/softbuffer" }` |
| **Argb8888 patch file** | `linux_rust/vendor/softbuffer/src/backends/wayland/buffer.rs` | Lines 102, 142: `wl_shm::Format::Argb8888` (not `Xrgb8888`) — enables per-pixel alpha for Wayland transparency |
| **Legacy backup** | `linux_baseline/` | **DO NOT EDIT.** Qt6/C++ reference. No build targets. |
| **Benchmark script** | `measure_runs.py` | Python 3. 3 runs × 10 samples at 1s intervals, reports S3/S10/VmHWM medians. |

### v1.7.1 Desktop and Android

- **Audio and power** · Desktop and Android use a perceptual −50 dB volume curve and 12 ms gain ramps. Android applies the ramp to decoded PCM in `AudioDsp.kt`. Editing a band or preset enables EQ. Desktop `E` opens the equalizer. Light Sleep (30 s desktop, 60 s Android) cancels desktop prewarming and handles idle or ended Android queues.
- **Desktop tray** · `minimize_to_tray = false` by default. `tray.rs` restores the window on Linux host or watcher loss and failed Windows icon restoration. Linux supports grouped D-Bus menu calls. `mpris.rs` forwards volume changes to the same persistence path as the UI. `remote.rs` scopes single-instance activation and `--show` to the profile.
- **Offline playlists** · `offline.rs` and `OfflineStore.kt` share files across playlists, check recorded file sizes and preserve audio if the index is corrupt or newer. Both downloaders reject partial HTTP responses. `audio_engine.rs` checks the cache again on wake and `ResolvingMediaSource.kt` checks at preparation time.
- **Playlist imports** · `playlist_share.rs`, `search.rs`, `ImportText.kt` and `Online.kt` handle YouTube continuations and SoundCloud set links. Both clients skip blocked SoundCloud entries before fetching metadata. Android counts unique tracks toward the 500-track limit across overlapping YouTube pages.
- **Local verification** · 562 Rust tests passed. Android had 119 tests (115 passed, 4 live tests skipped) and no lint errors. Clean Sway at 1020×660 with `border pixel 0` measured median raw RSS 27.88 MiB and `RssAnon` 3.20 MiB at 10 s, 0.00% idle CPU and one mapped font. Client-side decorations mapped a second font on both versions. Linux retained five `DT_NEEDED` libraries. The isolated D-Bus tray test passed.

### Previous releases and measurements (historical)

- v1.6.7: route-change Pause preservation, Linux device retry, full SoundCloud streams with artist/duration matching, sleep invalidation of Radio; 501 desktop / 73 Android tests (4 skipped), clean-XDG Sway 27.41 MiB raw RSS, 0.00% idle CPU, one font (2026-12-27; separate session).
- v1.6.6: 28.96 MiB raw RSS, one font, 0.00% idle CPU; 474 desktop / 63 Android tests. See README.md for v1.6.2–v1.6.4 benchmarks.
- v1.6.1 / v1.6.0: 28.57 / 28.84 MiB raw RSS; 427 / 417 desktop and 56 / 49 Android tests (4 / 3 skipped); one font, 0.00% idle CPU.
- v1.5.0 / v1.4.0 / v1.3.2 / v1.3.0 / v1.1.2 raw RSS: 28.47 / 26.62 / 26.59 / ~25.18 / 25.99 MiB; desktop tests: 384 / 373 / 360 / 336 / —.

## 2. Directory & Module Map

| Path | Core Responsibility | Key Public Types / Entry Points | Threading / Side Effects |
|---|---|---|---|
| `linux_rust/Cargo.toml` | Package manifest (`flyplayer 1.7.1`). Deps: slint 1.19 (software renderer, winit), serde/serde_json, ureq (TLS), image, libc. `[patch.crates-io]` softbuffer. `[profile.dev] debug = 0`; Release: `opt-level="z"`, `lto="thin"`, `codegen-units=1`, `strip=true`, `panic="abort"`. | — | — |
| `linux_rust/src/fs_safe.rs` | Shared zero-crate file-safety primitives: non-generic atomic byte/JSON writes, strict missing-vs-corrupt loader, private temp staging dirs, no-clobber publish, verified partial-download validation. | `atomic_write_bytes()`, `atomic_write_json()`, `sync_dir()`, `LoadOutcome`, `load_json_strict*()`, `TempJobDir`, `publish_no_clobber()`, `download_to_file_verified*()` | PID+counter `create_new` temp files + `sync_all` + rename; `0o700` Unix `TempJobDir` recursive `Drop`; cross-device copy fallback; rejects empty/truncated `Content-Length` transfers. |
| `linux_rust/src/child_guard.rs` | Unified zero-crate subprocess lifecycle & cancellation guard for `ffmpeg`/`yt-dlp`. | `ChildGuard` (`spawn`, `wait`, `wait_with_timeout`, `finish_stderr`), `StderrMode`, `configure_command()`, `cancel_async()`, `kill_pid()`, `kill_active_pid()`, `finish_cancellations()`, `output_cancellable_capped()`, `read_capped_and_drain()` | Applies `CREATE_NO_WINDOW` (Windows) + Unix `process_group(0)` (`setpgid`) process-tree kill; opt-in 128 KiB capped stderr drainer (0 extra threads when `Null`/`ManualPipe`); locked PID ownership; non-blocking UI cancel. |
| `linux_rust/src/tray.rs` | Opt-in native tray; Win32 popup menu or Linux StatusNotifierItem/dbusmenu using `mpris.rs`; host and watcher recovery. | `TrayHandle`, `TrayCommand`, `should_hide()` | Lazy platform worker; no added crates; default disabled. |
| `linux_rust/src/offline.rs` | Deduplicated, playlist-ref-counted store; atomic index, orphan reconciliation, local-first playback/gapless lookup. | `OfflineStore`, `OfflineDownloadManager`, `DownloadProgress` | Lazy single sequential cancellable worker; Settings cache accounting/clear. |
| `linux_rust/build.rs` | Compiles `vendor/miniaudio/miniaudio_shim.c` into static `miniaudio_shim` (`cc`/`ar` on Unix, `cl.exe`/`lib.exe` on Windows MSVC; zero Cargo crates) and `ui/app.slint`. On Windows only, runs MSVC `rc.exe` on `assets/flyplayer.rc` into `OUT_DIR/flyplayer.res`. | — | Build time only; zero external audio daemon linkage. |
| `linux_rust/src/main.rs` | App entry point. Wires Slint callbacks, event loop, Up Next (tracks local file renames and deletes, preserves the main queue index and refreshes prepared audio after edits), 30s pre-warm & hover prewarm, Artist View, Search Suggestions, Jam modal & guest drift sync, Sleep Timer (3s fade-out + volume restore), Home Session Resume card, YouTube Radio Autoplay, Save to Local, Synced Lyrics drawer, GP1 QR modal, and Mini glass mode. | `fn main()`, `AppState`, `GLOBAL_STATE`, `make_search_callback()`, `effective_queue_index()`, `refresh_next_track()` | Single-threaded Slint event loop. Spawns worker threads via `std::thread` for search/local-scan/prefetch/prewarm/radio/download/lyrics. `slint::invoke_from_event_loop` marshals results back. |
| `linux_rust/src/jam.rs` | Multi-listener HTTPS Jam 1-to-many Host/Guest sync over `ntfy.sh` pub/sub (room codes `FPJAM-<16_UPPER_ALNUM>`, topic `flyplayer-jam-<lower>`, `1.5s` drift threshold). | `DEFAULT_JAM_RELAY_URL`, `JAM_DRIFT_THRESHOLD_SECS`, `JamPayload`, `JamRole`, `JamEvent`, `JamClient`, `parse_jam_code()`, `jam_topic()`, `jam_invite_link()`, `normalize_relay_url()`, `compute_target_position()`, `should_nudge_seek()` | Desktop and Android publish an empty paused state for local or non-transferable tracks. Zero threads/RAM when Idle. Host posts on short-lived 128 KiB thread; Guest runs one 128 KiB streaming NDJSON thread (64 KiB line cap) with reconnect backoff; calls `trim_allocator()`. |
| `linux_rust/src/types.rs` | Shared domain types, zero-crate shuffle engine, Up-Next queue, playlist sort/filter helpers, and allocator trimming. | `SourceMode`, `RepeatMode`, `ShuffleState` (`peek_next_on_finish`), `UpNextQueue`, `PlaylistSortMode`, `sort_tracks()`, `matches_filter()`, `Track` (`channel_id`, `channel_url`), `Playlist`, `format_duration()`, `trim_allocator()` | `trim_allocator()` calls Linux `libc::malloc_trim(0)` to release unused allocator memory after transient work; no-op on other platforms. Domain types perform no I/O. |
| `linux_rust/src/audio_engine.rs` | Coordinates native MP3/FLAC/WAV and FFmpeg HTTP/MP4/M4A/OGG/OPUS playback. Up to two retries for 8s stalls or premature EOF; 3-tier 403 recovery, container retry, loudness normalization, 30s pre-warm and one 128 KiB gapless slot (12s trigger, 60s age limit, 3s handoff timeout). | `AudioEngine` (`new`, `play`, `play_with_cached`, `prepare_gapless`, `cancel_gapless`, `set_loudness_norm`, `toggle_play_pause`, `set_paused`, `resolve_file_loaded_autoplay`, `stop`, `seek_absolute`, `seek_relative`, `set_volume`, `cycle_repeat`, `drain_events`), `should_trigger_gapless()`, `should_trigger_prewarm()`, `AudioUpdate` | Local file operations block re-preparation and release matching current and gapless decoders on a worker. Lazy `miniaudio` + 128 KiB `Condvar` tick thread (`0.00%` idle CPU); `autoplay_on_load` mid-load pause guard; bounded, generation-checked loaders with isolated child ownership and off-UI cancellation + detached `fp-gapless` freed + `trim_allocator()` on stop/skip/seek/handoff. `auto_sleep` (default `true`): 30s single-shot idle timer uninitializes device, releases rings/EQ/paused ffmpeg/yt-dlp, evicts non-visible art + `trim_allocator()`; instant wake on Play/Seek/track select. |
| `linux_rust/src/audio_miniaudio.rs` / `linux_rust/vendor/miniaudio/miniaudio_shim.c` | Safe RAII + C shim (`miniaudio.h` v0.11.26, runtime `dlopen`, 48 kHz stereo `f32`, lazy 512 KiB `ma_pcm_rb`); 12ms (576-frame) linear gain ramping. | `AudioEngine`, `SAMPLE_RATE`, `CHANNELS`, `PCM_RING_FRAMES`, `PCM_REBUFFER_BYTES` | Lazy `fp_prefix_samples` allocation; lazy in-place 5-band `ma_biquad` chain (0 B when disabled/flat/sleeping). Windows UTF-16 paths; 96 KiB underrun hysteresis, EOF tail drain + atomic `eof_pending`; zero audio daemon `DT_NEEDED` libs. |
| `linux_rust/src/eq.rs` | Perceptual `-50 dB` exponential volume curve; 5-band EQ at `60/230/910/3600/14000 Hz`, RBJ biquad math, Bass Boost, auto pre-amp headroom. | `EqConfig`, `EqPreset`; 6 presets (Flat, Bass Boost, Vocal, Rock, Acoustic, Late Night) + Custom | Pure DSP math; no audio device or persistent buffers. |
| `linux_rust/src/audio_ffmpeg.rs` | On-demand `ffmpeg` PCM streamer (`-f f32le -ac 2 -ar 48000 pipe:1`, optional `-f <container_fmt>` and `-af dynaudnorm=f=150:g=15`, `12 KiB` ready threshold) + `ffprobe`/stderr duration probe. Direct inputs use `-probesize 16384 -analyzeduration 100000`; `pipe:0` uses FFmpeg's default probing. HTTP(S) reconnects use a 2s delay cap and 10s I/O timeout. Only identified live streams reconnect at EOF. | `FfmpegPcmStream` (`spawn_with_headers`, `spawn_ytdlp_piped_ffmpeg`), `StreamHeaders` (`is_live`, `container_fmt`, `loudness_norm`), `StreamError`, `READY_PREBUFFER_BYTES`, `is_native_miniaudio_ext`, `needs_ytdlp_resolve`, `build_ffmpeg_args`, `classify_ffmpeg_error` | 128 KiB reader thread with backpressure, `"No audio stream in file"` detection, instant PID kill + reap, `CREATE_NO_WINDOW`. |
| `linux_rust/src/search.rs` | Direct YouTube InnerTube search, `/browse` `lockupViewModel` artist fetch, `/next` Radio (`RD<videoId>`), 4-client `/player` with `AtomicU8` preference confirmed on PCM readiness, direct SoundCloud search & resolver (disk-cached `sc_client_id`, 401/403 invalidation), `suggestqueries` suggestions, `ytInitialData` fallback, and streaming `yt-dlp` fallback. | `SearchManager`, `SearchEvent`, `ResolvedStream` (`is_live`, `container_fmt`, `client_idx`), `fetch_artist_tracks()`, `fetch_radio_tracks()`, `parse_innertube_next_tracks()`, `extract_youtube_video_id_from_track()`, `default_soundcloud_client_id_path()`, `yt_player_client_order()`, `artist_browser_url()`, `fetch_search_suggestions()`, `try_resolve_youtube_innertube()`, `try_resolve_soundcloud_direct()`, `try_resolve_fast_only()`, `parse_ytdlp_print_line()`, `normalize_cache_query()`, `is_rtl_text()`, `is_rtl_track()`, `resolve_stream*()`, `resolve_playlist_url()` | Worker threads; `AtomicU64` cancellation. Lazy `OnceLock<ureq::Agent>` + disk-cached SC `client_id` (`$XDG_CACHE_HOME/flyplayer/sc_client_id`, bounded/prefix reads). `PageLruCache` (25 entries). |
| `linux_rust/src/autostart.rs` | Zero-crate cross-platform Launch on Startup (Linux XDG `autostart/flyplayer.desktop` with atomic write & Exec escaping; Windows direct `advapi32.dll` `HKCU\...\Run` FFI with RAII handle guard). | `is_enabled()`, `set_enabled(bool)`, `sync_if_enabled(bool)` | Zero I/O on startup when `launch_on_startup = false`; refreshes stale `Exec=` / Run path when `true` without resurrecting externally deleted/disabled entries. |
| `linux_rust/src/cache.rs` | Persistent recent/played mix cache, atomic `session.json` Resume store, isolated speculative stream cache (cap 24, `MAX_SPECULATIVE_BATCH = 5`), and generation-cancelled pre-warming. Both caches apply a 120s `expire` safety margin. | `TrackCache`, `CachedTrack`, `SavedSession`, `default_session_path()`, `load_session()`, `save_session()`, `clear_session()`, `PrewarmManager`, `peek_next_playback_track()`, `select_next_prewarm_track()`, `is_remote_stream_track()`, `is_stream_url_fresh()` | JSONL file I/O (max 200 entries, 2h TTL) + atomic PID-suffixed `session.json`. `PrewarmManager` passes the active generation to full stream resolution and runs 128 KiB threads (speculative calls pure-Rust `try_resolve_fast_only` only, never `yt-dlp`), calls `trim_allocator()`. |
| `linux_rust/src/config.rs` | INI config loading/saving/polling. Theme, font, density, Home/autostart toggles, playback/jam toggles, 0–100% volume persistence, `auto_sleep` (default `true`), `eq_enabled`/`eq_preset`/`eq_bands`/`eq_bass_boost`/`eq_bass_boost_amount`. | `AppConfig` (`local_folders`, `slider_center_out`, `font_family`, `font_scale`, `ui_density`, `start_on_home`, `launch_on_startup`, `display_name`, `loudness_norm`, `radio_autoplay`, `jam_relay_url`), `BackgroundMode`, `FontScale`, `UiDensity`, `ConfigWatcher`, `parse_hex_rgb()`, `load_volume()`/`save_volume()` | Atomic tmp+rename save. Backward-compatible `local_folder` single key + pipe-delimited `local_folders`. `ConfigWatcher` checks mtime on focus. |
| `linux_rust/src/fonts.rs` | Lazy system font enumeration and live search filtering for Settings custom font picker. | `list_system_fonts()`, `parse_fc_list_output()`, `parse_windows_font_output()`, `filter_fonts()` | Runs `fc-list` (Unix) or PowerShell `InstalledFontCollection` (Windows) only on demand when Settings opens; zero startup/idle cost. |
| `linux_rust/src/download.rs` | Single-slot background "Save to Local" downloader via `yt-dlp` + optional `ffmpeg`. | `SaveToLocalManager` (`new`, `start`, `cancel`, `is_busy`) | Private per-job staging and no-replace publication, `hide_window` on Windows, `trim_allocator()` on finish. |
| `linux_rust/src/local_tags.rs` | Pure-Rust zero-crate streaming embedded tag & lazy cover art parser. | `LocalTags`, `read_local_tags()`, `extract_cover_bytes()` | Bounded header reads only (ID3v2.2/2.3/2.4, FLAC `VORBIS_COMMENT`/`PICTURE`, MP4/M4A `moov.udta.meta.ilst`, skipping `mdat`); cover read capped at 8 MiB on demand. |
| `linux_rust/src/local_tag_write.rs` | On-demand `ffmpeg` metadata & cover art writer with atomic temp+rename replacement. | `EditableTags`, `check_edit_support()`, `read_editable_tags()`, `write_local_metadata()` | Writes MP3/FLAC/M4A and MP4 (text only). Ogg and Opus edits are disabled to preserve artwork. Exclusively reserves a hidden adjacent PID/counter temp file, validates non-empty output, atomic `fs::rename`, `trim_allocator()`. |
| `linux_rust/src/stats.rs` | Zero-timer local listening statistics & Mini-Wrapped aggregator. | `ActivePlayTracker`, `WrappedSummary`, `WrappedTrack`, `WrappedArtist`, `load_wrapped_summary()`, `reset_stats()`, `default_stats_path()` | Piggybacks on `AudioUpdate` playback events (counts play at 30s or 50% EOF on short tracks, ignores seeks); serialized atomic `stats.json` writes retain pending deltas in memory across read, decode or write failures. |
| `linux_rust/src/lyrics.rs` | Synced/plain lyrics fetcher (`LRCLIB /get` → duration-scored `/search` → `lyrics.ovh` fallback) and `[mm:ss.xx]` LRC parser. | `LyricLine`, `LyricsResult`, `parse_lrc()`, `parse_plain_lyrics()`, `active_line_index()`, `clean_track_metadata()`, `fetch_lyrics()` | Strips YouTube noise/featuring tags & generic uploaders; 256 KiB cap, `<= 4s` `lyrics.ovh` fallback, RTL detection, calls `trim_allocator()`. |
| `linux_rust/src/qr.rs` | Pure-Rust zero-crate ISO/IEC 18004 QR code matrix + RGBA encoder (V1–V28 Level L). | `MAX_QR_CHARS` (1500), `QrRgba`, `encode_qr_matrix()`, `encode_qr_rgba()` | On-demand only while `show-share-modal` is open; cleared + `trim_allocator()` on close. |
| `linux_rust/src/discord_rpc.rs` | Discord RPC over Unix sockets or cancellable Windows overlapped named pipes with bounded deadlines. | `DiscordRpc` (`from_config`, `update`, `state`, `is_connected`, `shutdown`), `PlaybackSnapshot`, `STATE_OFF`/`STATE_WAITING`/`STATE_CONNECTED` | Optional 128 KB worker thread spawned when `discord_rpc` is enabled. Empty/whitespace `discord_client_id` falls back to built-in `DEFAULT_DISCORD_CLIENT_ID` (`1578586205388284147`); custom override optional. 500ms debounce, 5s→30s→60s backoff while playing, `AtomicU8` state, shutdown needs no final ACK. |
| `linux_rust/src/remote.rs` | Unix-socket CLI remote (`--toggle\|--play\|--pause\|--next\|--prev\|--stop\|--status\|--join-jam`) & `flyplayer://jam/` / `https://.../jam#` deep links. | `MediaCommand` (`JoinJam`), `RemoteRequest`, `CliAction`, `RemoteStatus`, `RemoteServer`, `extract_jam_code_arg()`, `parse_cli_args()`, `try_send_join_jam()`, `run_cli_remote()` | Linux binds `$XDG_RUNTIME_DIR/flyplayer.sock` (fallback `/tmp/flyplayer-<uid>.sock`), unlinks only refused stale sockets on startup and checks device/inode on shutdown, 128 KiB thread with blocking `accept()`. Windows claims a per-user lock before loading settings and forwards activation or Jam codes via a message-only window and `WM_COPYDATA`. |
| `docs/jam.html` | Self-contained XSS-safe dark-glass Discord redirect page for `https://flyster67.github.io/FlyPlayer/jam#<CODE>`. | Parses `location.hash`, validates `FPJAM-...`, triggers `flyplayer://jam/<code>`, 1-click Copy Code fallback | Static HTML (`textContent` only, no `innerHTML`). |
| `linux_rust/src/mpris.rs` | Pure-Rust zero-crate Linux MPRIS2 D-Bus client over `UnixStream`. | `MprisSnapshot`, `MprisHandle` (`start`, `update`, `set_position_us`, `shutdown`) | 128 KiB thread using `libc::poll(-1)` on D-Bus + wake pipe (historical idle CPU `0.00%`); `AtomicI64` position; no `libdbus-1`/`libsystemd`. Non-Linux no-op stub. |
| `linux_rust/src/smtc.rs` | Zero-crate Windows System Media Transport Controls (SMTC) integration. | `SmtcSnapshot`, `SmtcHandle` (`start`, `update`, `shutdown`) | Dynamically loads `combase.dll`/`user32.dll` on Windows; fails silently if headless/unavailable. Non-Windows no-op stub. |
| `linux_rust/src/updater.rs` | GitHub latest-release check and numeric version comparison; current version comes from Cargo. | `CURRENT_VERSION`, `UpdateCheckResult`, `parse_semver()`, `is_newer_version()`, `parse_latest_release_json()`, `check_latest()`, `stage_windows_update()` (Windows), `open_linux_update_hint()` (Linux) | `main.rs` checks on a worker thread and marshals results to Slint. `ureq` timeout 8s, response cap 256 KB. Windows waits for staging confirmation from `update.ps1` before approving shutdown. Errors stay visible in Settings. Linux opens the release page and displays the update-script hint. |
| `linux_rust/assets/` | Source `flyplayer_icon.png` (2048×2048), runtime `flyplayer_icon_64.png` (64×64), Windows `flyplayer_icon.ico`, and resource script `flyplayer.rc`. | — | Slint uses the 64×64 PNG for the window icon (16 KiB decoded RGBA before backend copies); the large source PNG is not loaded for it. |
| `linux_rust/src/storage.rs` | Local persistence for favorites and playlists. | `Storage`, `AddTrackStatus` (`add_track_to_playlist_checked`, `move_track_in_playlist`, `toggle_favorite`, `update_local_track_metadata`, etc.) | A library lock protects snapshot checks and per-operation staged writes. Memory and favorite keys change only on success. Cross-file edits back up and restore favorites on a failed playlist replacement. Accepts root arrays and wrapped JSON. Only missing files start empty. Failed reads or invalid entries block edits to that collection. |
| `linux_rust/src/art.rs` | Lazy album art download/extraction, resize, ambient color, disk/memory LRU; Light Sleep evicts non-visible art cache. | `ArtManager` (`new`, `get_cached`, `request`, `request_cover`, `invalidate`, `evict_except`), `ArtResult` (46×46 thumb, 216×216 cover, ambient_rgb) | 2 workers (256 KiB stack), lazy on first `enqueue()`; HTTP(S)/`local-art://`; disk cache + 48-entry memory LRU; retain visible cover during sleep, then `trim_allocator()`. |
| `linux_rust/src/playlist_share.rs` | `GP1:` share code encode/decode, plain URL-per-line export (`encode_playlist_links`) & import (`extract_url_list_checked`, max 500 URLs / 256 KB), clipboard (`wl-copy`), Spotify/URL/JSON auto-detect. | `encode_playlist()`, `encode_playlist_links()`, `decode_share_code()`, `extract_url_list_checked()`, `extract_from_text()` → `ExtractedPlaylist` (`UrlList`), `resolve_decoded_playlist()`, `SharedEntry`, `DecodedPlaylist`, `ResolvedImport`, `copy_to_clipboard()` | URL-safe Base64 (no `=` padding, `-_` alphabet). Local tracks serialized as `["", display_name, "", "", "", duration, "local", byte_size, fingerprint]` — **never exposes filesystem paths**. Max code 256 KB, decoded 512 KB. `wl-copy` via `stdin` pipe. |
| `linux_rust/src/spotify_port.rs` | Zero-auth Spotify playlist and album porting: URL/URI resource parser, `__NEXT_DATA__` embed extractor, 2-stage YouTube→SoundCloud scored matcher. | `extract_spotify_resource()`, `extract_spotify_playlist_id()`, `fetch_spotify_playlist()`, `parse_spotify_embed_html()`, `parse_spotify_embed_html_for_kind()`, `score_candidate()`, `match_spotify_track_with()`, `port_spotify_playlist()`, `unique_playlist_name()`, `PortResult`, `SpotifyResource`, `SpotifyResourceKind`, `SpotifyTrack`, `SpotifyPlaylistData` | `ureq` playlist/album embed fetch (10s timeout, 4 MB cap); album imports use `Album — Artist` naming and fall back to the primary album artist for matching. 3-worker `std::thread::scope` pool (`CONCURRENCY = 3`, 150ms stagger), preserves track order, `AtomicBool` cancel flag, `yt-dlp --flat-playlist -j` search. |
| `linux_rust/src/local.rs` | Local file scanning, folder/image picker dialogs, FNV-1a fingerprinting, byte-preserving rename. | `scan_folder()`, `track_from_local_path()`, `ConfirmedFile`, `move_unique()`, `sanitize_track_title()`, `compute_file_fingerprint()`, `LocalIndex` | Only the newest scan updates the list. Rename and delete recheck the confirmed path and file identity. Names respect Windows device and UTF-16 limits. `fnv1a_64` fingerprint (≤192 KB full, >192 KB 3×64 KB windows + size). |
| `linux_rust/src/mp4_extract.rs` | Single-slot background MP4→MP3 extractor via `ffmpeg`. | `Mp4Extractor` (`new`, `start`, `is_busy`), `reserve_part()`, `extract_mp3_with_bin()` | Reserves an adjacent staging file exclusively and publishes without replacing existing files, adding a numeric suffix on collision. |
| `linux_rust/src/tiktok.rs` | 2-tier TikTok audio importer, URL matcher, self-healing `tiktok_index.json` dedup cache. | `TiktokManager` (`new`, `start_extract`, `cancel`), `TiktokIndex`, `TiktokExtractOutcome`, `is_tiktok_url()`, `extract_tiktok_url()` | Each job owns its staging directory through helper exit. The fallback checks the resolved ID before fetching media. Both tiers recheck the index before publishing without replacement. |
| `linux_rust/ui/app.slint` | Full UI; widened LTR volume slider with exact `%` readout, ASCII-only EQ modal, `cfg-auto-sleep` toggle; 64×64 window icon. | `TrackItem`, `PlaylistCardItem`, `LyricLineItem`, `Theme`, `AppWindow`, `show-eq-modal` | Glass shell; all overlays/drawers/modals (including `show-eq-modal`) and `mini-mode` strictly `if`-gated for ~0 passive RAM. |
| `linux_rust/ui/fluid-slider.slint` | Custom Slint slider with `wheel-step` scroll stepping. | `FluidSlider` (`center-out`, `wheel-step`, 70ms click-jump easing + 1:1 live drag) | Classic LTR fill by default; center-out opt-in in Settings. |
| `linux_rust/vendor/softbuffer/src/backends/wayland/buffer.rs` | Vendored Wayland SHM buffer. Patched to use `Argb8888` format for per-pixel alpha compositing. | `WaylandBuffer` (`new`, `resize`, `attach`, `released`, `mapped_mut`), `create_memfile()` | Wayland `wl_shm_pool`. `memfd_create` + `MmapMut`. `AtomicBool` release tracking. Pool grows to next power-of-2. |
| `linux/Makefile` | Build & install orchestration (`PREFIX ?= $(HOME)/.local`). | Targets: `all`, `install`, `uninstall`, `clean`, `test` | Always invokes Cargo for target freshness, copies `flyplayer` + `flyplayer-linux` symlink; `install` installs bin, `.desktop`, and 256×256 icon. |
| `linux/flyplayer.desktop` | FreeDesktop application entry. | Both installers expand the template to an escaped absolute executable path with `%u`, `MimeType=x-scheme-handler/flyplayer;`, `Icon=flyplayer`, `StartupWMClass=flyplayer` | Installed to `$(PREFIX)/share/applications/flyplayer.desktop`; `xdg-mime` registered on install. |
| `scripts/install.sh` | Portable POSIX `sh` Linux release tarball installer. | `./install.sh` | Installs `flyplayer`, symlink, `.desktop`, icon, `xdg-mime` handler under `~/.local`, and copies default `config.config` only if absent. |
| `linux/config.config` | Default INI; `auto_sleep = true` (30s idle Light Sleep); `eq_enabled`, `eq_preset`, `eq_bands`, `eq_bass_boost`, `eq_bass_boost_amount`. Volume persists separately at 0–100%. | Keys: `opacity`, `background_mode`, `wallpaper_path`, `bg_hex`, `card_hex`, `border_hex`, `accent_hex`, `frosted_grain`, `startup_prefetch_count`, `font_family`, `font_scale`, `ui_density`, `start_on_home`, `launch_on_startup`, `display_name`, `loudness_norm`, `radio_autoplay`, `jam_relay_url`, `tiktok_dir`, `tiktok_fallback_api`, `discord_rpc*` | Keep `display_name =` blank by default. |
| `scripts/install.ps1` | Windows quick install from the latest GitHub Release ZIP. | 1-line PowerShell install command in `README.md` | Installs to `%LOCALAPPDATA%/FlyPlayer`, copies install settings into `%APPDATA%/flyplayer` only if absent, registers `HKCU:\Software\Classes\flyplayer`, creates Start menu shortcut, and launches. |
| `scripts/update.ps1` | Windows updater for an existing installation. | `-NotifyReady`, `-WaitPid`, `-InstallDir`, `-Relaunch` | Validates staged files, backs up replaced files, preserves settings, commits `version.txt` last and rolls back failed installs. Relaunches on request after success or completed rollback. |
| `scripts/Update-FlyPlayer.bat` | Windows manual update entry point. | Double-click from the installation folder | Runs adjacent `update.ps1` with `-Relaunch`. |
| `scripts/update.sh` | Linux source-checkout updater. | `./scripts/update.sh` | Runs `git pull --ff-only` and `make -B -C linux` from the repository root. |
| `scripts/verify.sh` | One-command local guardrail (`--fast`, default, `--release`). | `scripts/verify.sh [--fast\|--release]` | Runs Rust tests, Clippy, static invariants (`PROJECT_MAP.md <= 350`, `Argb8888`, approved Cargo deps, 0 dup Win32 FFI, 0 tracked keystores/APKs), Android tests+lint, and release `DT_NEEDED` check. |
| `test_fixtures/` | Shared sanitized Desktop + Android JSON parity fixtures (6 files). | `gp1_share_codes`, `url_list_import`, `jam_frames`, `soundcloud_edge_cases`, `youtube_continuations`, `lyrics_and_rtl` | Consumed directly by `linux_rust/src/fixture_parity.rs` (`cargo test`) and `SharedFixturesParityTest.kt` (`./gradlew testDebugUnitTest`). |
| `android/` | Kotlin + Jetpack Compose + Media3 1.5.1 + NewPipeExtractor v0.27.1 + ZXing + CameraX Android port (`versionCode 17`, `versionName 1.7.1`; originally contributed by [@idanknafo](https://github.com/idanknafo)). | `data/` (`Jam.kt`, `Online.kt`, `ResolutionJob.kt`, `RtlText.kt`, `ShareCode.kt`, `ImportText.kt`, `QrCodec.kt`, `Lyrics.kt`, `Stats.kt`, `Library.kt`, `SpotifyPort.kt`, `OfflineStore.kt`, `OfflineDownloader.kt`), `playback/` (`PlaybackService.kt`, `SleepTimer.kt`, `PlaybackQueue.kt`, `ResolvingMediaSource.kt`), `ui/` (`FlyApp.kt`, `Glass.kt`, `PlayerViewModel.kt`, `QrScannerModal.kt`), `test/` (`ParityUnitTest.kt`, `ParityV140UnitTest.kt`, `ParityV150UnitTest.kt`, `ParityV160UnitTest.kt`, `ParityV161UnitTest.kt`, `HomeAndSettingsTest.kt`, `ScreenshotTest.kt`, `OnlineLiveTest.kt`, `HardeningTest.kt`) | v1.6.1 parity: LTR-locked seek/volume sliders, reactive `playlistId` selection, YouTube/SoundCloud Load More pagination & page cache, `+PL` + inline Create & Add, plain URL-per-line import/`Copy Links`, Spotify album embed + NBSP fix, 0 `produceState` in `FlyApp.kt`. v1.7.x · `playback/AudioDsp.kt`, `playback/LightSleepController.kt`, `V170Part1UnitTest.kt`; perceptual `-50 dB` ExoPlayer volume with a 12 ms PCM ramp + exact `%` readout; 60s `PlaybackService` Light Sleep (Jam-aware, exact position restore); lazy `Equalizer`/`BassBoost` AudioFX + `EqualizerModal`; `autoSleep`/EQ settings in `UiSettingsStore`. |
| `measure_runs.py` | RAM benchmark harness. | `run_single()`, `main()` | Spawns binary, samples `/proc/{pid}/status` (VmRSS/VmHWM) every 1s for 10s, 3 runs, reports medians. |

---

## 3. Runtime Architecture & Data Flows

### Android playback and persistence

- YouTube starts with VISIONOS using anonymous visitor data from the watch page. Android and desktop send both content checks and rotate four clients. Playback progress confirms the preferred client. Media3 default headers yield to the per-stream User-Agent. A 403 retries the effective page, including an alternate, with the same budget, position and play intent. The original playlist entry stays intact.
- The bounded resolver cancels queued jobs and disconnects released requests. Active headers live independently of cached URLs, whose expiry is capped by query or path signatures minus the safety margin.
- Jam reconnects request the latest room state. The room inbox keeps the newest pending frame by host timestamp independently of playback generation. Delayed commands check media identity. Compose shows Pause while active media is buffering with playWhenReady set.
- PlaybackService tracks the sleep deadline with elapsedRealtime, fades and restores volume, and handles end-of-track sleep including Repeat One. The UI observes service state, so swiping the task away during playback leaves the timer running.
- Serialized Android library writes check AtomicFile creation, sync and commit. Only successful saves update the visible collection. Failed writes and blocked edits to unreadable playlists produce a recoverable error.

### Wayland Transparency & Glass Rendering

- **`Argb8888`** format in vendored `softbuffer/src/backends/wayland/buffer.rs` (lines 102, 142) enables per-pixel alpha.
- **`BackgroundMode`** enum (`config.rs`): `Transparent` (0, desktop shows through), `Wallpaper` (1, image behind glass), `Color` (2, solid `bg_hex`).
- Glass stack in `app.slint` (line 478–526): optional wallpaper image → `bg_color.with-alpha(opacity)` tint → `ambient_color` radial gradient (album-art derived) → procedural frosted grain (128×128 deterministic PRNG texture, `generate_frosted_grain_image()` in `main.rs`) → specular rim border (3-stop linear gradient).
- **`apply_theme()`** (`main.rs:112`) pushes `AppConfig` values + ambient RGB to the `Theme` global.

### Pure-Audio Playback Lifecycle (`audio_engine.rs`)

1. `AudioEngine::new(on_wakeup)` stores the wakeup callback without touching audio hardware or spawning threads (historically **0.00% idle CPU**, **25.72 MiB** RSS).
2. First `play(url)` lazily initializes `audio_miniaudio::AudioEngine` (`fp_ma_init()`, runtime `dlopen` of Pulse/PipeWire/ALSA) and a 128 KiB `Condvar` tick thread (200ms while playing or buffering; sleeps when paused/stopped).
3. Local `.mp3`/`.flac`/`.wav` files use `ma_decoder` (zero subprocesses). Known durations skip scanning. For unknown lengths, a worker opens a separate decoder and publishes only to the current generation. Native seeks resume only when playback is requested. Remote URLs and `.mp4`/`.m4a`/`.ogg`/`.opus` use `FfmpegPcmStream` after resolution if needed. Video-only `.mp4`s emit `"No audio stream in file"`.
4. Cached and gapless URLs must have more than 120s left before `?expire=` or `/expire/` timestamps. Finite HTTP inputs use `+discardcorrupt` and normal EOF. Only explicit live metadata enables `+nobuffer` and `-reconnect_at_eof 1`. Live URLs bypass the stream cache.
5. PCM mode lazily allocates a 512 KiB ring (65,536 frames). Startup needs 12 KiB or a shorter EOF tail. On `FileLoaded`, `resolve_file_loaded_autoplay()` honors a mid-load pause. After an underrun, 96 KiB hysteresis keeps output silent until the ring refills or EOF allows the tail to drain. Silence does not advance playback position.
   - YouTube 403s invalidate cached URLs, including failed gapless prebuffers. Skip rejected clients for this track and rotate through VISIONOS, WEB_EMBEDDED_PLAYER, ANDROID_VR and IOS before yt-dlp. URL resolution and piped playback both disable the yt-dlp disk cache.
6. During active HTTP(S) loading or playback, more than 8s without progress triggers recovery. For a pipe seek, increasing yt-dlp byte counts also count as progress until the bounded prefix is consumed or the first PCM arrives. Pause and producer EOF suspend stall detection. EOF more than 3s before a known end shares the two-retry limit. Each retry invalidates the cache and resumes at the current position: fresh `yt-dlp` resolution, then a `yt-dlp` pipe, or direct retries for plain streams. At the limit, a stall stops with an error; early EOF follows normal completion.
   - The fallback runs in a private directory under the system temp directory and removes it after reaping the producer. It pipes `yt-dlp --no-part -P temp:<temp_dir> --no-cache-dir --quiet --no-warnings --no-playlist --hls-use-mpegts` stdout to FFmpeg `-i pipe:0`. The selector is `bestaudio[ext=webm]/bestaudio[protocol^=http][protocol!*=m3u8]/bestaudio/best`.
   - A reader drains `yt-dlp` stderr, retaining the last 16 KiB. If FFmpeg produces no PCM, the engine waits up to 500 ms for `yt-dlp` to exit. A nonzero exit takes precedence: report the last `ERROR:` line or last nonempty line (up to 400 characters), falling back to the exit code.
   - YouTube URL resolution uses visionos,default. HTTP 403, unavailable format or a failed pipe before PCM triggers one bestaudio/best pipe retry with default,visionos,android_vr. After an unavailable upload, desktop and Android can search YouTube once for title and artist, exclude the failed ID and score matches for playback only. Saved playlists retain the original URL.
7. With ≤30s left, prewarm the next URL; with ≤12s left, prepare up to 128 KiB of gapless PCM. Both peek at Up Next before the main queue, respecting shuffle and skipping prediction for Repeat One. Queue edits, pause, seek, stop and end-of-track sleep invalidate preparation.
8. At EOF, `fp_data_callback` drains a prepared 16,384-frame stereo ring directly into the current output buffer. The UI adopts the matching decoder or FFmpeg stream without replaying the prefix. Handoff requires matching, error-free, nonempty ready PCM, a fresh URL and a slot aged ≤60s. If no new PCM or EOF arrives within 3s of HTTP(S) handoff, invalidate the cache and restart normally at the current position.
9. On `TrackFinished`, Repeat One replays the current track. Otherwise, consume Up Next first, then resume from the saved main queue index. Repeat All wraps; Repeat Off advances or stops. `trim_allocator()` releases transient heap on stop/EOF.

### Volume Restore & Debounce

- Volume persists as `0.0..=1.0` scalar (`0%–100%`) in `~/.config/flyplayer/volume`; zero is mute. `eq.rs` maps to a `-50 dB` perceptual exponential curve; the C callback applies a 12ms (576-frame) linear gain ramp.
- On startup: `load_volume()` → `volume_to_mpv()` → `audio.set_volume()`.
- On drag: `on_volume_changed` sets audio engine volume immediately (and updates `sleep_pre_fade_vol` if a Sleep Timer fade is active), marks `volume_dirty = true`, starts 350ms debounce timer.
- On close / `on_close_requested`: `flush_dirty_volume()` writes final value. Also called on `close_window` callback.
- Conversion helpers in `config.rs`: `volume_to_mpv(scalar)` = `(scalar × 100).round()`, `mpv_to_volume(vol)` = `clamp(vol/100, 0.0, 1.0)`; widened LTR slider displays the exact `%` value and supports wheel stepping.

### Search Pipeline (`search.rs`)

1. `SearchManager::search()` cancels the previous generation. `normalize_cache_query()` preserves trimmed HTTP URLs verbatim and normalizes whitespace and ASCII case in free text for `(source, query, start, end)` page keys; non-ASCII text is preserved. `PageLruCache` holds 25 pages.
2. On a cache miss, a worker handles non-URL YouTube queries through a direct InnerTube POST (~400–650 ms). A shared lazy `OnceLock<ureq::Agent>` initializes on first use (4s connect / 5s total timeout; responses capped at 2 MiB).
3. If the first InnerTube page fails, fetch YouTube search HTML and parse `ytInitialData`; if that fails, use yt-dlp. URL searches and other sources use yt-dlp directly.
4. `load_more()` requests 20-track pages using InnerTube continuation tokens keyed by the same query or URL and page start. Missing or failed continuations fall back to yt-dlp pagination.
5. Optimized yt-dlp flags: `--no-config --lazy-playlist --flat-playlist -j --no-warnings --ignore-errors --skip-download --no-check-formats --socket-timeout 10`, plus `--playlist-start N --playlist-end M`; YouTube adds `--extractor-args youtube:skip=dash,hls,translated_subs`.
6. The fallback `BufReader` parses JSON lines → `mpsc::channel` → collector: first 3 tracks emitted individually (`STREAM_FIRST_INDIVIDUAL`), then batches of up to 5 / 50ms. Empty YouTube results retain punctuation-normalization and YouTube Music retries.
7. Direct and fallback results populate the page cache and emit `SearchEvent` callbacks → `slint::invoke_from_event_loop`. Generation checks at I/O boundaries discard stale results; transient response buffers are dropped before `types::trim_allocator()`.

### Cache & Prefetch (`cache.rs`)

- `TrackCache` stores `recent_cache.jsonl` (max 200 `CachedTrack` entries).
- `record_search_results()` and per-query pruning use `normalize_cache_query()` for consistent `last_query` keys across whitespace and ASCII-case variations.
- `recent_mix(source, limit)` returns top tracks by score for empty-search instant startup.
- `top_prefetch_candidates()` returns tracks without fresh stream URLs.
- `spawn_startup_prefetch()` resolves stream URLs in the background. Cache lifetime is capped at the earlier of the 2h TTL and the signed URL’s `expire` timestamp minus 120s.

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
- On focus, `poll_changed()` checks mtime and returns changed settings or a read error. No timer runs while idle.
- **`mark_synced()`**: called after `AppConfig::save()` to update mtime, preventing self-reload.
- The watcher skips reloads while Settings is open.
- Loading accepts UTF-8 with or without a BOM and BOM-marked UTF-16. Only a missing file triggers creation. Saving refuses unreadable files and replaces valid settings atomically.

### Windows Portability Shims

- `#[cfg(windows)]` branches preserve Unix behavior: `config.rs` and `storage.rs` use `%APPDATA%/flyplayer` for config, volume, favorites, and playlists; `cache.rs`, `art.rs`, and TikTok storage use `%LOCALAPPDATA%/flyplayer`; `local.rs` defaults to `%USERPROFILE%/Music`.
- `local.rs` uses PowerShell/Windows Forms folder and image pickers; clipboard access uses PowerShell `Get-Clipboard` (`main.rs`) and `clip` (`playlist_share.rs`).
- `discord_rpc.rs` connects to Windows named pipes (`\\.\pipe\discord-ipc-{0..9}`) instead of Unix sockets. `tiktok.rs` cancels Windows children with `taskkill`.
- `main.rs` selects the Windows GUI subsystem; `types.rs::hide_window()` sets `CREATE_NO_WINDOW` for helper processes (no-op elsewhere). `build.rs` compiles `vendor/miniaudio/miniaudio_shim.c` with `cl.exe`/`lib.exe` and embeds `assets/flyplayer.rc` via `rc.exe`.

---

## 4. Slint UI Contract (`ui/app.slint` ↔ `main.rs`)

### Globals

| Global | Properties |
|---|---|
| `Theme` | `opacity`, `bg-mode` (0/1/2), `has-wallpaper`, `wallpaper-image`, `bg-color`, `card-color`, `border-color`, `accent-color`, `ambient-color`, `grain-alpha`, `grain-image`, `slider-center-out`, `font-family`, `font-scale`, `ui-density`, `compact` |

### Structs

| Struct | Fields |
|---|---|
| `TrackItem` | `id`, `url`, `title`, `artist`, `duration-str`, `source`, `has-art`, `art` (image), `is-favorite`, `is-mp4`, `can-rename`, `is-rtl` |
| `PlaylistCardItem` | `id`, `name`, `count`, `expanded`, `sort-label`, `can-reorder`, `tracks: [TrackItem]` |
| `LyricLineItem` | `text`, `is-rtl` |
| `StatsTrackItem` | `rank`, `title`, `artist`, `plays-str`, `is-rtl` |
| `StatsArtistItem` | `rank`, `name`, `plays-str`, `is-rtl` |

### Key AppWindow Properties (bound in `main.rs`)

- **EQ / Light Sleep**: `show-eq-modal`, `eq-active`, `eq-enabled`, `eq-preset`, `eq-bands`, `eq-bass-boost`, `eq-bass-amount`, `eq-preamp`, `cfg-auto-sleep`. Volume: `0%–100%`, persisted `0.0..=1.0`, `-50 dB` perceptual curve + 12ms gain ramp.

- **Source/search**: `active-source` (0–4), `search-query`, `search-is-rtl`, `status-text`, `status-is-error`, `show-retry`, `show-load-more`, `is-loading`
- **Track list**: `tracks: [TrackItem]`, `selected-index`, `playing-index`
- **Now playing**: `current-title`, `current-artist`, `current-has-art`, `current-art`, `current-is-fav`, `is-playing`, `is-buffering`, `repeat-label`, `shuffle-enabled`, `position-sec/str`, `duration-sec/str`, `volume`, `seek-dragging` (guards seek previews from playback ticks)
- **Playlists**: `playlist-names: [string]`, `playlist-cards: [PlaylistCardItem]`, `active-playlist-index`, `selected-playlist-index`, `selected-playlist-track-index`, `playing-playlist-index`, `show-playlist-picker`, `picker-track-index`, `picker-playlist-index`, `picker-new-playlist-name`
- **Modals & Overlays**: `show-artist-view`, `show-search-suggestions`, `show-settings-modal`, `cfg-opacity/bg-mode/wallpaper-path/bg-hex/card-hex/border-hex/accent-hex/frosted-grain/prefetch-count` + `cfg-*-preview` colors + `cfg-discord-rpc`, `cfg-discord-rpc-show-song`, `cfg-discord-client-id`, `cfg-discord-rpc-status`; `show-name-modal`, `modal-is-rename`, `rename-track-mode`, `rename-track-index`, `modal-input`; `show-delete-modal`, `delete-track-index`, `delete-track-title`; `show-share-modal`, `share-is-import`, `share-text`, `share-status`, `spotify-porting`, `spotify-port-progress`; `show-spotify-done-modal`, `spotify-done-summary`, `spotify-done-note`, `spotify-failed-tracks`; `show-tiktok-modal`, `tiktok-modal-state`, `tiktok-url-input`, `tiktok-status`, `tiktok-ready-title`, `tiktok-already-in-library`; `mp4-extracting`; `show-stats-modal` (`stats-total-plays`, `stats-total-time`, `stats-top-tracks`, `stats-top-artists`, `stats-confirm-reset`); `show-tag-editor-modal` (`tag-editor-path`, `tag-editor-title`, `tag-editor-artist`, `tag-editor-album`, `tag-editor-has-cover`, `tag-editor-cover-image`, `tag-editor-cover-path`, `tag-editor-saving`, `tag-editor-status`)
- **Home Screen & Navigation**: `show-home-screen`, `start-on-home`, `home-greeting`, `home-stats-summary`, `home-recent-tracks`, `home-top-playlists`, `home-fav-count`, `home-local-count`; callbacks `open-home()`, `home-quick-action(int)`, `home-recent-activated(int)`, `home-playlist-activated(int)`
- **Settings Customization**: `cfg-font-family`, `cfg-font-scale` (0=Normal/1=Large/2=XL), `cfg-ui-density` (0=Comfortable/1=Compact), `cfg-start-on-home`, `cfg-launch-on-startup`, `cfg-font-query`, `cfg-font-list`, `cfg-font-loading`; callbacks `apply-accent-preset(string)`, `apply-glass-preset(int)`, `settings-font-search(string)`, `settings-select-font(string)`, `cfg-toggle-launch-on-startup(bool)`
- **Settings updates**: `updater-current-version`, `updater-status-text`, `updater-checking`, `updater-has-update`

### Playback and overlays

- Elapsed time updates independently of duration. Pointer seeking requires a positive duration. A paused Jam join seeks the engine, and seeking before the first synced lyric clears the highlight and resets scroll. Escape dismisses the topmost overlay. Favorite changes patch matching ID or URL rows in place across visible models.

### Settings and Home greeting

- On desktop, the **Welcome Name** field binds to `cfg-display-name`. When empty, it shows `Auto (username)` if `cfg-os-user` supplies a username, or `Auto` otherwise. Edits preview the Home greeting immediately. Cancel restores the saved greeting. Save writes the trimmed `display_name` atomically through `AppConfig::save()`.
- Android Settings uses `displayName`. A blank value leaves the Home greeting plain.

### RTL Alignment

- `search::is_rtl_text()` detects the first strong directional character, including Hebrew and Arabic ranges, while skipping neutral punctuation, digits, and emoji.
- `search::is_rtl_track()` checks the title, then the artist when the title is neutral. `main.rs` sets `TrackItem.is-rtl` and `AppWindow.search-is-rtl`; Slint uses these flags for right-to-left alignment in the search bar and track title/artist rows.

### Callbacks (all wired in `main.rs`)

| Category | Callbacks |
|---|---|
| Window | `drag-window`, `minimize-window`, `maximize-window`, `close-window`, `toggle-mini-mode` |
| Navigation | `source-selected(int)`, `search-changed(string)`, `search-submitted(string)`, `retry-search`, `load-more`, `browse-local` |
| Tracks | `track-selected(int)`, `track-activated(int)`, `track-fav-toggled(int)`, `extract-mp3(int)`, `queue-track(int)`, `save-track-to-local(int)`, `save-current-to-local`, `open-rename-track(int)`, `rename-local-track(int,string)`, `open-delete-track(int)`, `confirm-delete-local-track(int)`, `open-tag-editor(int)`, `tag-editor-choose-cover()`, `save-tag-editor()`, `close-tag-editor()` |
| Stats | `open-stats-modal()`, `close-stats-modal()`, `reset-stats()` |
| Queue / Lyrics | `toggle-queue-overlay`, `close-queue-overlay`, `up-next-move(int,int)`, `up-next-remove(int)`, `up-next-clear`, `up-next-activate(int)`, `toggle-lyrics`, `close-lyrics` |
| TikTok | `tiktok-paste-clipboard`, `tiktok-start-extract(string)`, `tiktok-cancel-extract`, `tiktok-play-now(string)`, `tiktok-finish-ready(string)` |
| Playlists | `playlist-toggle-expanded(int)`, `playlist-track-activated(int,int)`, `playlist-track-fav-toggled(int,int)`, `playlist-track-remove(int,int)`, `playlist-queue-track(int,int)`, `playlist-save-track-to-local(int,int)`, `playlist-track-move(int,int,int)`, `playlist-cycle-sort(int)` |
| Transport | `play-pause`, `prev-track`, `next-track`, `cycle-repeat`, `toggle-shuffle`, `shuffle-favorites`, `shuffle-playlist(int)`, `toggle-current-fav`, `seek-preview(float)`, `seek-to(float)`, `cancel-seek()`, `volume-changed(float)` |
| EQ | `open-eq-modal()`, `close-eq-modal()`, `eq-toggle-enabled(bool)`, `eq-select-preset(string)`, `eq-band-changed(int,float)`, `eq-toggle-bass-boost(bool)`, `eq-bass-boost-changed(float)`, `eq-reset()` |
| Playlist CRUD | `new-playlist(string)`, `create-playlist-and-add(string,int,int)`, `close-playlist-picker()`, `rename-playlist(int,string)`, `delete-playlist(int)`, `assign-to-playlist(int,int,int)`, `share-playlist(int)`, `copy-share-code(string)`, `copy-playlist-links()`, `import-playlist(string)`, `close-share-modal`, `cancel-spotify-port()` |
| Keyboard | `key-shortcut(string)` — `"seek_back"` (−5s), `"seek_fwd"` (+5s); Space=play-pause, R=cycle-repeat, S=toggle-shuffle, Q=queue, L=lyrics, M=mini-mode, Return=activate selected, Escape=close modals |
| Settings | `open-settings`, `preview-settings`, `save-settings`, `cancel-settings`, `browse-wallpaper`, `check-updates`, `apply-update`, `settings-add-local-folder`, `settings-remove-local-folder(int)`, `cfg-toggle-launch-on-startup(bool)` |

### Slint Components (internal)

| Component | Purpose |
|---|---|
| `GlassButton` | Reusable glass-effect button with `active`, `enabled`, `clicked` |
| `FluidSlider` | Seek / volume / settings slider from `ui/fluid-slider.slint`: `value`, `maximum`, `center-out`, `wheel-step` scroll stepping, 70ms click-jump easing, `dragging`, `moved(float)`, `released(float)`, `cancelled()`. |
| `TrackRow` | Single track row with art, title, artist, duration, fav/remove buttons |
| `ColorHexRow` | Settings modal hex color editor with live preview |

---

## 5. On-Disk Files & Schemas

| File | Path | Format | Notes |
|---|---|---|---|
| **Config** | `$XDG_CONFIG_HOME/flyplayer/config.config` or `%APPDATA%/flyplayer/config.config` | Plain-text INI (`key = value`). `#`/`;` comments. | Linux uses absolute `XDG_CONFIG_HOME` for all `~/.config` paths below, defaulting to `~/.config`. Windows imports the file beside the executable only when user settings are missing. `display_name` stores the trimmed **Welcome Name** override for the Home greeting. If missing or blank, use the first nonblank value from `USER` then `LOGNAME` on Unix, or `USERNAME` on Windows. If none is available, show a plain greeting. Keys include `local_folder` / `local_folders` (pipe-delimited) and `slider_center_out` (`false` = classic, `true` = center-out). `opacity` 0.0–1.0, `frosted_grain` 0.0–0.25, `startup_prefetch_count` 0–10. |
| **Offline index** | `<data_dir>/offline/offline_index.json` | JSON: `{version, entries}`; entries track hash, filename, extension, bytes and playlist references. | Atomic replacement + orphan reconciliation; shared `<hash>.<ext>` files; Android app-private offline directory. |
| **Volume** | `~/.config/flyplayer/volume` | Single float `0.0..=1.0` (`0%–100%`) + newline. | Atomic tmp+rename. Missing/malformed → `1.0`; perceptual gain applied at playback, not persisted. |
| **Favorites** | `~/.config/flyplayer/favorites.json` | JSON: root array `[Track, ...]` or wrapped `{"favorites":[…]}` / `{"tracks":[…]}`. | C++ compat: accepts both shapes on load, saves as root array. `Track` has `artUrl` alias for `art_url`. |
| **Playlists** | `~/.config/flyplayer/playlists.json` | JSON: root array `[Playlist, ...]` or wrapped `{"playlists":[…]}`. | C++ compat: same dual-shape loading. Each `Playlist` has `id`, `name`, `tracks: [Track]`. |
| **Recent cache** | `~/.config/flyplayer/recent_cache.jsonl` | Newline-delimited JSON. Each line: `CachedTrack` with fields: `track`, `last_query`, `last_used_ts`, `play_count`, `stream_url`, `stream_expires_ts`, `container_fmt`, `client_idx`. | Max 200 entries. Atomic PID-suffixed tmp+rename. |
| **Session resume** | `~/.config/flyplayer/session.json` | JSON: `{track, position_secs}`. | Atomic PID-suffixed tmp+rename on pause/close; clamps NaN/negative to `0.0`. |
| **SoundCloud client ID** | `~/.cache/flyplayer/sc_client_id` | Plain ASCII token (8–64 chars). | Loaded before scraping `soundcloud.com`; cleared & re-discovered once on HTTP 401/403. |
| **Stats** | `~/.config/flyplayer/stats.json` | JSON: `{version, total_plays, total_seconds, tracks: {key: {title, artist, source, plays, total_seconds}}, artists: {name: {plays, total_seconds}}}`. | Atomic tmp+rename writes; `trim_allocator()` on modal close/reset. |
| **Art cache** | `~/.cache/flyplayer/art/` | `{fnv1a_hash:016x}_thumb.png` (46×46) + `{fnv1a_hash:016x}_cover.png` (216×216). | FNV-1a hash of art URL. Atomic tmp+rename writes. |

---

## 6. Hard Invariants & Guardrails (Do Not Break)

### Runtime, Vendored Patch & Legacy Guardrails
- **Zero Mesa/OpenGL/tokio/wgpu** (`renderer-software` + patched softbuffer SHM); **zero unapproved Cargo crates** (only `slint` 1.19, `serde`/`serde_json`, `ureq` TLS-only, `image`, `libc`); **RSS ≤ 35 MB** (re-measure with `measure_runs.py`); **Idle CPU = 0.00%** (lazy audio init + `Condvar` tick thread).
- **`softbuffer` Argb8888 patch intact** (`vendor/softbuffer/src/backends/wayland/buffer.rs` lines 102, 142: `wl_shm::Format::Argb8888` for Wayland transparency). **Never edit `linux_baseline/`** (unmodified Qt6/C++ RAM reference).
- **Share codes & JSON compat**: `GP1:` never serializes local paths (`["", display_name, "", "", "", duration, "local", byte_size, fnv1a_fingerprint]`, explicit FNV-1a constants `0xcbf29ce484222325`/`0x100000001b3`, exact skip notice `"Did not transfer song: (<name>)---- because it was local"`). `favorites.json`/`playlists.json` load root-array and wrapped shapes; `Track` accepts `artUrl` alias.

### Model Delegation Rules
- Daily `00:00` UTC+8 rotation between `sol-exec` (`gpt-6.1-sol`) and `astra-exec` (`gpt-6.3-astra`), anchored at **`2026-12-31` = `sol-exec`**, **`2027-01-01` = `astra-exec`**, alternating daily.
- On weekdays, do **not** use `/swarm` and do **not** write code manually with Helium; delegate coding to the active CLI (`sol-exec`/`astra-exec`).
- **Never** inspect, `cat`, or read `sol-exec`/`astra-exec` wrapper scripts (CLI invocation only). Never use `google/gemini-3.8-flash`.

### Pre-Commit Feature Gate
1. **Sleep/Wake**: Light Sleep (30s desktop / 60s Android) releases buffers/decoders cleanly; Play/Seek/select wakes with exact state & position.
2. **Non-blocking Cancel/PGID**: UI cancel uses `cancel_async()` (never `.wait()`/`.join()` on UI thread); Unix PGID & Windows `taskkill /T /F` reap entire subprocess trees.
3. **Mutation/Cache Invalidation**: Queue/library/rename/delete/tag/offline edits invalidate stale caches, prewarm, and prepared gapless slots.
4. **Escape Preview Rollback**: Pressing Escape or Cancel restores saved theme/greeting/seek/modal preview state without mutating persisted config.
5. **Corrupt/Partial I/O Safety**: Use `fs_safe` (`LoadOutcome`, `atomic_write_*`, `TempJobDir`, `publish_no_clobber`, verified downloads); corrupt files block overwrites rather than resetting to empty.
6. **Cross-Platform/Headless CI Parity**: Keep `#[cfg(unix)]`/`#[cfg(windows)]` parity, exact 5 Linux `DT_NEEDED` libs (`<= GLIBC_2.39`), Windows `/MT` `+crt-static`, and headless-safe tests.
7. **1 Real End-to-End Wiring Test**: Every user-visible feature/fix includes at least one real end-to-end wiring or regression test proving behavior.

---

## 7. Build, Test & Benchmark Commands

All agents and local builds **must** use `/tmp/flyplayer/` (scratch: `/tmp/flyplayer/work/`) and `scripts/dev-cache.sh`: `restore` before builds, `test` for Rust tests (auto-restores), `save` before `clean`. Archive: `~/.cache/flyplayer-target.tar.zst`.
`[profile.fast]` (`--profile fast`) is for local installs only. **Use `--release` for RSS/size benchmarks and CI.**

```bash
export CARGO_TARGET_DIR=/tmp/flyplayer/target GRADLE_USER_HOME=/tmp/flyplayer/gradle
export CARGO_BUILD_JOBS=4
# One-command guardrail (--fast skips Android/release; --release also builds & checks DT_NEEDED)
scripts/verify.sh --release
# Individual test commands
scripts/dev-cache.sh test
(cd android && ./gradlew testDebugUnitTest lintDebug --max-workers=4)

# Release build (creates linux/flyplayer + linux/flyplayer-linux symlink)
make -B -C linux RUST_BIN="$CARGO_TARGET_DIR/release/flyplayer"

# RAM benchmark (target: normalized median S10 ≤ 26.75 MiB)
python3 measure_runs.py --clean linux/flyplayer

# Visual verification (Sway/Wayland): verify glass transparency, ambient tint, frosted grain, Settings live preview
linux/flyplayer
```

### Desktop Release Workflow
Linux CI (`ubuntu-24.04`) enforces `<= GLIBC_2.39` and exact 5 `DT_NEEDED` libs (`libm.so.6`, `libfontconfig.so.1`, `libgcc_s.so.1`, `libc.so.6`, `ld-linux-x86-64.so.2`). Windows CI uses `/MT` + `+crt-static` (0 `VCRUNTIME*.dll`/`MSVCP*.dll`), `ilammy/msvc-dev-cmd@v1` (`arch: x64`) + `rc.exe` for `flyplayer.ico` (64×64 PNG at runtime), and verifies updater staging/rollback. Releases bundle `FlyPlayer-windows-x86_64.zip` (`flyplayer.exe`, `yt-dlp.exe`, `ffmpeg.exe`, `config.config`, `update.ps1`, `Update-FlyPlayer.bat`, `version.txt`, `WINDOWS_README.txt`), `FlyPlayer-linux-x86_64.tar.gz`, and `FlyPlayer-android.apk`.

### Maintenance Rule
> Update `PROJECT_MAP.md` in the same session whenever files, schemas, or callbacks change. Keep **≤ 350 lines**. Re-verify metrics when build/runtime behavior changes.

### Earlier Releases (v1.0.7 – v1.3.0)
- **v1.3.0 (2026-12-13):** Compact Home (`start_on_home = true`), lazy font picker, font scaling, glass themes, Compact density, Android parity; 336 tests, ~25.18 MiB Sway RSS, 0.00% idle CPU.
- **v1.2.0 (2026-12-12):** Android full desktop parity (`android/`, originally by [@idanknafo](https://github.com/idanknafo)) + `build-android` CI job.
- **v1.1.0–v1.1.2 (2026-12-12):** Replaced `libmpv` with vendored `miniaudio.h` + on-demand `ffmpeg`; clean-XDG RSS **57,768 → 26,336 kB (25.72 MiB, −54.4%)**, `0.00%` idle CPU.
- **v1.0.7–v1.0.8 (2026-12-12):** Up-Next, Save to Local, local tags/art, LRCLIB lyrics, `GP1:` QR, Mini mode, CLI remote, MPRIS2, SMTC, Linux release tarball CI.
