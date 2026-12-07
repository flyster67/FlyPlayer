<p align="center">
  <img src="linux_rust/assets/flyplayer_icon.png" width="120" alt="FlyPlayer" />
</p>
<h1 align="center">FlyPlayer</h1>
<p align="center">
  A minimalist, ultra-low-RAM (~56 MB RSS, 0% idle CPU) open-source Linux/Wayland frosted-glass music player built with Rust, Slint, and libmpv.
</p>

## Key Features

- True Wayland `Argb8888` transparency with Transparent / Wallpaper / Color modes and a live in-app Settings modal.
- YouTube Music & SoundCloud progressive streaming via `yt-dlp --lazy-playlist`, an instant startup track cache, and background stream pre-warming.
- Local audio and native `.mp4` audio playback (`vid=no`, no pre-conversion), on-demand `ffmpeg` MP3 export, byte-preserving inline rename, and file deletion.
- Automatic TikTok sound import to persistent MP3 storage, inline rename, and a fallback resolver for download-disabled links.
- Stackable, collapsible playlists; `GP1:` sharing that matches local files by size and fingerprint without exposing paths; zero-auth Spotify playlist and album porting with scored YouTube → SoundCloud matching.
- Linux Discord Rich Presence without an additional RPC crate, with live progress timestamps, privacy toggles, and clickable YouTube/SoundCloud links.

## Downloads (Windows & Linux)

See [GitHub Releases](https://github.com/flyster67/FlyPlayer/releases).

- **Windows 10/11 (64-bit):** Download `FlyPlayer-windows-x86_64.zip`, extract it, and double-click `flyplayer.exe`.
- **Linux:** Build from source using the instructions below.

## Dependencies & Build

Requires a Linux/Wayland session, `make`, the Rust toolchain (`cargo` and `rustc`), `libmpv` (including development/linker files), `yt-dlp`, `ffmpeg`, and `wl-copy` (from `wl-clipboard`).

From the repository root:

```sh
make -C linux
./linux/flyplayer
```

The active implementation is in `linux_rust/`; `linux/Makefile` builds and copies the Rust release binary.

## Configuration & Discord RPC Setup

Edit [linux/config.config](linux/config.config) for opacity, background mode, wallpaper, theme colors, frosted grain, startup prefetch count, TikTok storage/resolver, and Discord settings. Settings provides live theme previews. Set `discord_rpc = false` to disable presence or `discord_rpc_show_song = false` to hide track details.

Discord Rich Presence works out of the box with FlyPlayer's built-in Application ID (`1578586205388284147`); keep desktop Discord running. Creating a custom Discord Developer Portal application and overriding the ID is optional:

1. Create a custom application in the [Discord Developer Portal](https://discord.com/developers/applications) and copy its **Application ID**.
2. Under **Rich Presence → Art Assets**, upload `linux_rust/assets/flyplayer_icon.png` with the asset key `flyplayer_icon`.
3. Override `discord_client_id` in `config.config` or **Settings → Discord App ID** with your Application ID; keep `discord_rpc = true` and `discord_rpc_icon_key = flyplayer_icon` in the config. A blank ID restores the built-in default.

The icon file is currently missing from `linux_rust/assets/`; add it at the path above for the README image and Discord upload.

## Performance Benchmarks

Reported clean-XDG comparison:

| Implementation | RSS |
| --- | ---: |
| FlyPlayer (Rust + Slint) | 56.08 MB |
| Qt6 baseline | 85.80 MB |

Recorded idle CPU: **0.00%**, using libmpv's wakeup callback.

The comparison figures have no checked-in measurement log. [PROJECT_MAP.md](PROJECT_MAP.md) records a separate **57,984 kB (56.62 MB)** clean-XDG result. Memory use varies with playback and cache state.

## License

[GNU GPL v3](LICENSE).
