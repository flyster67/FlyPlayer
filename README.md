<p align="center">
  <img src="linux_rust/assets/flyplayer_icon.png" width="120" alt="FlyPlayer" />
</p>
<h1 align="center">FlyPlayer</h1>
<p align="center">
  A minimalist, ultra-low-RAM (27.88 MiB raw clean-XDG Wayland RSS, 3.20 MiB RssAnon, 0.00% idle CPU) open-source Linux/Wayland, Windows & Android frosted-glass music player built with Rust, Slint, vendored miniaudio, and on-demand ffmpeg.
</p>

## Key Features

- **Fixes in v1.7.1 (Desktop & Android)**
  - Offline downloads reject partial responses. Playback checks for newly downloaded or cleared tracks when waking on desktop and when preparing a track on Android.
  - Press `E` on desktop to open the equalizer. Adjusting a band or choosing a preset enables EQ. Android smooths PCM volume changes over 12 ms.
  - Linux restores the window if the tray host disappears and saves MPRIS volume changes. Windows restores the window if the tray icon cannot be recreated after Explorer restarts.
  - Playlist imports skip blocked SoundCloud tracks. Overlapping YouTube pages on Android count each track once toward the 500-track limit.

- **New in v1.7.0 (Desktop & Android)**
  - Perceptual `-50 dB` volume, 12ms gain ramp and exact percentage readout; Auto Light Sleep (30s Desktop / 60s Android); lazy 5-band Equalizer + Bass Boost with cascaded frequency-response headroom.
  - Opt-in desktop tray (Windows native menu / Linux StatusNotifierItem), watcher-loss recovery, `--show` and profile-scoped single-instance activation; `minimize_to_tray = false` by default.
  - Offline playlist downloads with deduplicated, ref-counted storage, a cancellable sequential worker, local-first playback/gapless lookup, and Settings cache size / Clear Offline Cache.
  - YouTube and SoundCloud playlist URL import with pagination (YouTube: 500-track cap), SoundCloud short links and ordered stub hydration; existing `GP1:`, URL-list and Spotify imports remain supported.

- **Playback and library fixes in v1.6.7**
  - Desktop plays finite HTTP tracks from the opening samples through the end. Long piped seeks can keep downloading while they make progress. Live streams retain low-latency playback and reconnect at EOF.
  - A Windows audio device change respects Pause. On Linux, reconnect a missing audio device and press Play to retry the selected track.
  - Android keeps the sleep timer in the playback service when you dismiss the app. Pause works while buffering, and a failed save leaves the last saved library visible.
  - Both platforms check the artist and duration before substituting an upload, prefer full SoundCloud streams over previews, and discard pending Radio results when the sleep timer expires.

- **Playback and library fixes in v1.6.4**
  - Prepared audio starts on the next frame when a track ends. Seeking from the end of a local file respects pause, and duration scans run in the background.
  - Elapsed time stays visible while the duration is unknown. Escape closes one overlay at a time, and favorite changes appear across open views.
  - Joining a paused Jam takes you to the host's position. Seeking before the first lyric clears the highlight.
  - Android retries rejected YouTube streams across four clients and honors end-of-track sleep during Repeat One. Windows updates restore the previous installation if file replacement fails.

- **Desktop buffering and playback recovery (v1.6.2):**
  - **Stream retries:** If audio stalls for over 8 seconds or ends more than 3 seconds early, FlyPlayer retries up to twice from your playback position. FFmpeg reconnects HTTP(S) streams with a 2-second maximum delay and a 10-second I/O timeout. Cached links expire 120 seconds early to avoid starting playback with a nearly expired URL.
  - **Piped playback fallback (v1.6.5)** — FlyPlayer prefers audio-only streams and falls back to a combined stream when needed. FFmpeg ignores video with `-vn`. If YouTube reports an unavailable format or HTTP 403, yt-dlp retries once with alternate clients and `bestaudio/best` at the same position. If decoding fails before audio starts, FlyPlayer can show the `yt-dlp` error (up to 400 characters from the last 16 KiB of diagnostics).
  - **Gapless playback and Up Next:** Editing Up Next refreshes the prepared track. After queued songs finish, playback continues from your place in the main queue. If a gapless stream delivers no new audio or end signal within 3 seconds, FlyPlayer reloads it.
  - **Fewer interruptions:** The desktop player allocates a 512 KiB ring only for PCM streaming. After an underrun, it waits for 96 KiB of audio or the end of the stream before resuming. The playback clock stays still during silence caused by buffering.

- **Built-In Launch on Startup (v1.6.2):**
  - Zero-crate cross-platform autostart (`autostart.rs`) with an in-app **Settings -> Launch on Startup** toggle (`launch_on_startup = false` by default).
  - **Linux:** Atomic XDG autostart entry at `$XDG_CONFIG_HOME/autostart/flyplayer.desktop` (fallback `$HOME/.config/autostart/flyplayer.desktop`) with XDG `Exec=` escaping and `Hidden=true` / `X-GNOME-Autostart-enabled=false` awareness.
  - **Windows:** Zero-subprocess Win32 `advapi32.dll` Registry FFI (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\FlyPlayer`) — no UAC/console flash, native Task Manager Startup apps integration.
  - **Stale-Path Self-Heal & Zero Overhead:** Silently updates moved/reinstalled binary paths when enabled without resurrecting externally disabled/deleted entries; zero filesystem/registry I/O on startup when disabled.

- **Playlist UX, Load More Pagination, RTL Slider & Plain Link-List Import/Export (v1.6.1):**
  - **1:1 LTR Seek & Volume Sliders:** Locked Android seek/volume sliders to LTR geometry with final-release coordinate accuracy and verified Desktop `FluidSlider` (classic & center-out) under RTL titles.
  - **Instant `+PL` & Inline Playlist Creation:** Added unmistakable `+PL` / Add-to-Playlist actions across Search, Favorites, Local, Artist View, Home, and Now Playing, plus an inline **New Playlist → Create & Add** flow inside the picker modal and reactive playlist updates without stale filters.
  - **Reliable YouTube & SoundCloud Load More:** Persisted InnerTube continuation tokens and SoundCloud `next_href` (`linked_partitioning=1`, fresh `client_id` replacement) with per-page LRU caching, O(N) ID deduplication, and clear `Loading...` states.
  - **Plain URL-Per-Line Import & Copy Links + Spotify Parity:** Auto-detects Spotify playlist/album URLs (including Android album parity), `GP1:` codes, JSON, or newline-separated URL lists (ignoring `#` comments, up to 500 links), plus one-click **Copy Links** export alongside `GP1:` / QR.
- **Multi-Listener HTTPS Jam, Session Resume, Radio Autoplay, Sleep Timer & Loudness Norm (v1.6.0):**
  - **HTTPS Jam (`ntfy.sh`):** 1-to-many Host/Guest synchronized playback (`FPJAM-...` codes, `1.5s` drift nudge) with clickable `flyplayer://jam/` deep links (`docs/jam.html` Discord redirect page), zero idle threads/RAM when inactive, and optional custom `jam_relay_url`.
  - **Lyrics Overhaul:** Strips YouTube presentation/featured tags and generic channel suffixes; cascades LRCLIB `/get` → duration-scored `/search` (`<= 8s` delta) → `lyrics.ovh` plain fallback.
  - **Speed & Discovery:** Remembers the last working YouTube InnerTube `/player` client, persists SoundCloud `sc_client_id` to disk (auto-invalidated on 401/403), pre-warms next tracks at `<= 30s` and gapless PCM at `<= 12s`.
  - **Playback QoL:** Home **Session Resume** (`session.json`), **YouTube Radio Autoplay** (`/next` `RD<videoId>`), **Sleep Timer** (`Off`/`15m`/`30m`/`60m`/`End of Track`, 3s fade-out + volume restore, `0.00%` idle CPU), opt-in **Loudness Normalization** (`dynaudnorm` on desktop, `LoudnessEnhancer` on Android), and full **Android v1.6.0 parity**.
- **Extra-Compact Home Screen:** Quick-launch greeting, recent tracks, top playlists, and listening stats summary on startup, with a **Keep Legacy Screen** toggle (`start_on_home = false`) in Settings.
- **In-App Artist View, Direct SoundCloud Search & Instant Suggestions (v1.5.0):** Clickable artist names across track rows, Now Playing, and Home open an in-app Artist View (YouTube `/browse` `lockupViewModel` & SoundCloud tracks, plus external browser action); direct zero-subprocess SoundCloud track search (~342 ms) with prefix-read `client_id` lookup; debounced search suggestions (`suggestqueries`, ~234 ms); and expanded top-5 speculative hover prewarm.
- **Custom Fonts, Scale, Presets & Density:** Lazy system font picker (`fonts.rs`), UI font scale (`Normal`/`Large`/`XL`), one-click **Accent** and **Glass Theme Presets**, and a **Compact** UI density mode.
- True Wayland `Argb8888` transparency with Transparent / Wallpaper / Color modes, a live in-app Settings modal, and a **Mini / Compact Glass Mode** (`M` shortcut).
- YouTube, YouTube Music & SoundCloud progressive streaming via `yt-dlp --lazy-playlist`, an instant startup track cache, and single-slot next-track stream pre-warming.
- Ephemeral **Play Next / Up-Next Queue** (`Q` shortcut) and one-click **Save to Local** offline downloader (`yt-dlp` + optional `ffmpeg` atomic staging).
- Zero-passive-RAM **Synced Lyrics Drawer** (`L` shortcut, powered by LRCLIB with `[mm:ss.xx]` auto-scroll and per-line RTL support).
- Fast direct YouTube InnerTube search (~400–650 ms) with automatic `ytInitialData` HTML and `yt-dlp` fallbacks, normalized query caching, and optimized `yt-dlp` flags.
- Automatic Hebrew/RTL detection and right-to-left alignment in the search bar, track rows, and lyrics.
- **Shuffle** for Favorites & Playlists: transport bar toggle, `S` keyboard shortcut, and one-click Shuffle buttons on Favorites and every Playlist card, using a zero-crate Fisher-Yates index order that preserves visible list order and works with Repeat One / Repeat All.
- Local audio and native `.mp4` audio playback (`vid=no`, no pre-conversion), multiple Local folders, zero-crate ID3v2/FLAC/MP4 tag & lazy cover art parsing, live client-side filtering (Local/Favorites/Playlists), on-demand `ffmpeg` MP3 export, byte-preserving inline rename, **Local Metadata & Cover Art Editor** (MP3, FLAC and M4A support text and artwork, MP4 supports text only, and Ogg/Opus editing is disabled to preserve embedded artwork), and file deletion.
- **Local Listening Stats (Mini-Wrapped):** Zero-timer playback tracking with atomic `stats.json` persistence, Top 10 Artists & Top 10 Songs with RTL alignment, and 2-click reset.
- Automatic TikTok sound import to persistent MP3 storage, inline rename, and a fallback resolver for download-disabled links.
- Stackable, collapsible playlists with manual track reordering, sort modes (`Order`/`Title`/`Artist`/`Time`), and duplicate prevention; `GP1:` sharing with built-in QR code generation (`<= 1,500` chars) and path-free local fingerprint matching; zero-auth Spotify playlist and album porting.
- `FluidSlider` with 70ms click-jump easing, 1:1 live drag, and an optional **Center-Out** progress fill style in Settings.
- Linux Discord Rich Presence without an additional RPC crate, with live progress timestamps, privacy toggles, and clickable YouTube/SoundCloud links.
- **OS & Wayland Media Integration:** Zero-crate Unix-socket CLI remote (`--toggle`, `--play`, `--pause`, `--next`, `--prev`, `--stop`, `--status` single-line JSON for Waybar/polybar/Sway/Hyprland), pure-Rust Linux MPRIS2 (`org.mpris.MediaPlayer2.flyplayer` over `UnixStream`, zero `libdbus-1`/`libsystemd`), and zero-crate Windows SMTC media controls.

## Downloads (Windows, Linux & Android)

See [GitHub Releases](https://github.com/flyster67/FlyPlayer/releases).

- **Windows 10/11 (64-bit), manual download:** Download [FlyPlayer-windows-x86_64.zip](https://github.com/flyster67/FlyPlayer/releases/latest/download/FlyPlayer-windows-x86_64.zip), extract it, and double-click `flyplayer.exe`.
- **Linux (x86_64, Wayland/X11):** Download [FlyPlayer-linux-x86_64.tar.gz](https://github.com/flyster67/FlyPlayer/releases/latest/download/FlyPlayer-linux-x86_64.tar.gz), extract it, and run `./install.sh` (installs binary to `~/.local/bin`, `.desktop` entry, icon, and default `config.config` if missing), or build from source below.
- **Android APK:** Download [FlyPlayer-android.apk](https://github.com/flyster67/FlyPlayer/releases/latest/download/FlyPlayer-android.apk); see the [Android guide](android/README.md) for installation, features, and screenshots.

### Windows Quick Install (1-Line PowerShell)

Run in PowerShell to install the latest release in `%LOCALAPPDATA%\FlyPlayer`, create a Start menu shortcut, and launch FlyPlayer:

```powershell
irm https://raw.githubusercontent.com/flyster67/FlyPlayer/main/scripts/install.ps1 | iex
```

## Updating FlyPlayer

- **In-app:** Open **Settings → Check for Updates → Update & Restart**. Windows updates and restarts automatically; Linux opens the release page and prompts you to run the script below.
- **Windows manual (1-click):** Double-click `Update-FlyPlayer.bat` in the FlyPlayer installation folder, or re-run the 1-line PowerShell install command above. Existing `config.config` settings are preserved.
- **Linux:** Run `./scripts/update.sh` from the repository root to pull the latest changes and rebuild.

## Dependencies & Build

Requires a Linux/Wayland session, `make`, a C compiler (`cc`), the Rust toolchain (`cargo` and `rustc`), `yt-dlp`, `ffmpeg`, and `wl-copy` (from `wl-clipboard`). Zero `libmpv` required.

From the repository root:

```sh
make -C linux
make -C linux install   # installs flyplayer, .desktop entry, and icon to ~/.local
./linux/flyplayer
```

To uninstall: `make -C linux uninstall`.

### CLI Remote Control (Linux / Waybar / Sway / Hyprland)

```sh
flyplayer --toggle   # play/pause
flyplayer --next     # next track
flyplayer --prev     # previous track
flyplayer --status   # compact JSON: {"status":"Playing","title":"...","artist":"...","source":"...","position":12.3,"duration":180.0}
```

Also supports `--play`, `--pause`, and `--stop`. The active implementation is in `linux_rust/`; `linux/Makefile` builds and copies the Rust release binary.

## Configuration & Discord RPC Setup

Use **Settings** or edit `~/.config/flyplayer/config.config` on Linux (`$XDG_CONFIG_HOME/flyplayer/config.config` if configured) or `%APPDATA%\flyplayer\config.config` on Windows. The [default configuration](linux/config.config) lists options for opacity, background mode, wallpaper, theme colors, frosted grain, startup prefetch count, `local_folders` / `local_folder`, `slider_center_out`, TikTok storage/resolver, and Discord settings. Settings provides live theme previews. Set `discord_rpc = false` to disable presence or `discord_rpc_show_song = false` to hide track details.

Discord Rich Presence works out of the box with FlyPlayer's built-in Application ID (`1578586205388284147`); keep desktop Discord running. Creating a custom Discord Developer Portal application and overriding the ID is optional:

1. Create a custom application in the [Discord Developer Portal](https://discord.com/developers/applications) and copy its **Application ID**.
2. Under **Rich Presence → Art Assets**, upload `linux_rust/assets/flyplayer_icon.png` with the asset key `flyplayer_icon`.
3. Override `discord_client_id` in `config.config` or **Settings → Discord App ID** with your Application ID; keep `discord_rpc = true` and `discord_rpc_icon_key = flyplayer_icon` in the config. A blank ID restores the built-in default.

## Performance Benchmarks

| Implementation | RSS | `Private_Dirty` or `Anonymous` as marked | Idle CPU | Unit tests | Verified |
| --- | ---: | ---: | ---: | ---: | --- |
| Original C++/Qt6 baseline | 85.80 MB (reported) | — | — | — | — |
| **FlyPlayer v1.7.1 (clean XDG, Wayland)** | **27.88 MiB** | **3.20 MiB (`RssAnon`)** | **0.00%** | **562 passed** | **2026-12-31** |
| **FlyPlayer v1.7.0 (clean XDG, Wayland)** | **31.35 MiB** | **3.62 MiB (`RssAnon`)** | **0.00%** | **552 passed** | **2026-12-29** |
| **FlyPlayer v1.6.7 (clean XDG)** | **27.41 MiB (24.84 MiB norm)** | **3.18 MiB (Anonymous)** | **0.00%** | **501 passed** | **2026-12-27** |
| **FlyPlayer v1.6.4 (clean XDG)** | **28.96 MiB (26.39 MiB norm)** | **3.19 MiB (Anonymous)** | **0.00%** | **469 passed** | **2026-12-26** |
| FlyPlayer v1.6.3 (clean XDG) | 28.95 MiB (26.38 MiB norm) | 3.21 MiB (Anonymous) | 0.00% | 449 passed | 2026-12-26 |
| **FlyPlayer v1.6.2 (clean XDG, double-buf / norm)** | **28.34 MiB (25.77 MiB norm)** | **3.10 MiB (`Anonymous`)** | **0.00%** | **447 passed** | **2026-12-25** |
| FlyPlayer v1.6.1 (clean XDG, double-buf / norm) | 28.57 MiB (26.00 MiB norm) | 3.20 MiB (`Anonymous`) | 0.00% | 427 passed | 2026-12-25 |
| FlyPlayer v1.6.0 (clean XDG, double-buf / norm) | 28.84 MiB (26.27 MiB norm) | 3.21 MiB (`Anonymous`) | 0.00% | 417 passed | 2026-12-25 |
| FlyPlayer v1.5.0 (clean XDG, double-buf / norm) | 28.47 MiB (25.90 MiB norm) | 3.20 MiB (`Anonymous`) | 0.00% | 384 passed | 2026-12-25 |
| FlyPlayer v1.3.0 (Home & Legacy, normalized clean XDG) | ~25,780 kB (25.18 MiB) | 3,692 kB (3.61 MiB) | 0.00% | 336 passed | 2026-12-13 |
| FlyPlayer v1.1.0 (Rust + Slint + miniaudio, clean XDG) | 26,336 kB (25.72 MiB) | 3,508 kB (3.43 MiB) | 0.00% | 264 passed | 2026-12-12 |
| FlyPlayer v1.0.8 (Rust + Slint + libmpv, clean XDG) | 57,768 kB (56.41 MiB) | 15,552 kB (15.19 MiB) | 0.00% | 238 passed | 2026-12-12 |
| FlyPlayer v1.0.7 (Rust + Slint, clean XDG) | 59,228 kB (57.84 MiB) | — | 0.00% | 211 passed | 2026-12-12 |
| FlyPlayer v1.0.6 (Rust + Slint, clean XDG, Dec 9) | 55,036 kB (53.75 MB) | — | 0.00% | 139 passed | 2026-12-09 |
| FlyPlayer v1.0.4 (Rust + Slint, populated cache) | 68,104 kB (66.51 MB) | 19,608 kB (19.15 MB) | 0.00% | — | — |

The v1.7.1 figures are medians at 10 seconds over three launches on headless Sway (1020×660, `border pixel 0`). The published v1.7.0 binary measured 26.44 MiB raw RSS and 3.19 MiB `RssAnon` in the same session. Both mapped only Cantarell with Sway managing the border. Client-side decorations added a title-bar font to both processes. Android passed 115 tests, skipped four opt-in live tests and had no lint errors.

v1.7.0 verification: **552 desktop tests, 0 warnings**; **113 Android tests (0 failures, 4 skipped), 0 lint errors**. Same-session v1.6.7 comparison: Wayland **30.14 MiB** RSS / **3.61 MiB** `RssAnon`; X11 **31.98 MiB** for v1.7.0 vs **32.37 MiB** for v1.6.7. v1.7.0 retains **0.00% steady-state idle CPU**, **1 mapped font**, and exactly **5 `DT_NEEDED`** libraries. The historical v1.6.7 row uses a separate 2026-12-27 session.

Historical v1.6.7 verification: 501 desktop tests passed without warnings; Android had 73 tests passed and four opt-in live tests skipped. That Linux release binary was 18,789,576 bytes.

Three clean-XDG launches on headless Sway at 1020×660 and 1× scale gave identical medians for RSS at 3 and 10 seconds and peak RSS (28,072 KiB or 27.41 MiB). Subtracting one 2,632 KiB Wayland buffer gives 25,440 KiB (24.84 MiB) normalized RSS. A separate idle run measured 18,606 KiB PSS, 3,256 KiB anonymous memory, one mapped font (Cantarell-VF.otf) and 0.00% CPU in both 5-second windows.

FlyPlayer v1.1.0 clean-XDG RSS (26,336 kB / 25.72 MiB — down 54.4% from v1.0.8 after dropping `libmpv`, `Private_Dirty` 3,508 kB, `Pss` 10,360 kB, 0.00% idle CPU) and 264 passing unit tests (`cargo test --manifest-path linux_rust/Cargo.toml`) are verified as of 2026-12-12; see [PROJECT_MAP.md](PROJECT_MAP.md). Memory use varies with playback, system libraries, and cache state.

## Contributors

- [@idanknafo](https://github.com/idanknafo) contributed the Android APK port.

## License

[GNU GPL v3](LICENSE).
