# FlyPlayer for Android

The FlyPlayer Android APK port was contributed by [@idanknafo](https://github.com/idanknafo).

## Downloads

| APK | Use |
| --- | --- |
| [FlyPlayer-android.apk](https://github.com/flyster67/FlyPlayer/releases/latest/download/FlyPlayer-android.apk) | Signed release APK for Android 8.0+ (API 26+). |

**Upgrading from v1.6.3 or earlier?** The v1.6.4 APK uses a new persistent signing key. If Android rejects the update, export your playlists and save any favorites you want to keep before uninstalling the old app. Uninstalling clears app data.

The release certificate SHA-256 fingerprint starting with v1.6.4 is `3950de2bee2b1209f2be7ae400bfa382153a4de72840365594aff1c672c7ac2a`.

## Features

- **Compact Home Screen & Keep Legacy Screen:** Quick-launch Home tab with greeting, listening stats summary, recent tracks, and top playlists, plus a **Keep Legacy Screen** toggle in Settings.
- **Theme Presets, Custom Fonts, Scale & Density:** In-app Settings sheet with Accent & Glass Theme presets, system/custom font picker, font scale (`Normal`/`Large`/`XL`), and **Compact** UI density.
- Search and play YouTube and SoundCloud tracks, or paste a track link directly into the search box.
- Browse local music, add folders with **Choose Folder**, and edit local track Title/Artist/Album/Cover metadata.
- Save Favorites and manage playlists: reorder tracks, sort (`Order`/`Title`/`Artist`/`Time`), prevent duplicates, and live-filter Local, Favorites, and Playlists.
- **Offline Playlist Downloads:** Use **Download Offline** on a playlist to cache remote tracks sequentially, with progress and cancellation. Cached tracks play without resolving a network stream. Shared tracks use one file; **Remove Offline**, deleting a playlist, or removing a track only frees files no other playlist needs. Manage storage in **Settings → Offline Cache**. Local tracks are skipped; **Resume Download** retries incomplete playlists. Segmented-only streams cannot be cached.
- Import Spotify, YouTube, or SoundCloud playlist links, desktop `GP1:` share codes, QR codes (via CameraX **Scan QR**), or playlist JSON; share playlists via `GP1:` text or QR code.
- **Fisher-Yates Shuffle** in Now Playing and one-tap Shuffle on Favorites and Playlist cards, plus an ephemeral **Up-Next Queue** (`Queue` action & sheet).
- **Synced Lyrics** powered by LRCLIB with live `[mm:ss.xx]` highlighting, auto-scroll, and per-line RTL alignment.
- **Mini-Wrapped Listening Stats** (Total Plays, Total Time, Top 10 Songs/Artists, 2-click Reset).
- Automatic Hebrew/Arabic RTL detection in Search, track rows, Now Playing, Lyrics, and Stats.
- Use lock-screen controls and album art, Quick Panel media controls, and automatic pause when headphones or earbuds disconnect.
- Swipe the mini player to skip tracks or open the full player; playback continues when the phone rotates.
- See your home-screen wallpaper through the glass interface.

## Install (Samsung Galaxy)

These steps follow [INSTALL.txt](INSTALL.txt).

1. Download **FlyPlayer-android.apk** using the link above.
2. If Auto Blocker is on, turn it off: **Settings → Security and privacy → Auto Blocker → Off**.
3. Open **My Files** and tap **FlyPlayer-android.apk**. In-place upgrades require a matching signing certificate.
4. If prompted, allow **Install unknown apps** for My Files, then tap **Install**.
5. Turn **Auto Blocker back on**. FlyPlayer keeps working.
6. Open FlyPlayer and allow **Music and audio** and **Notifications** (and **Camera** when scanning a QR code).

## Test checklist

- [ ] **YouTube:** Search for a song, tap it, and confirm it plays.
- [ ] **SoundCloud:** Search for a song and play it. Go+ tracks are subscriber-only; FlyPlayer should show an error and skip to the next track.
- [ ] Paste a YouTube or SoundCloud link into the search box and confirm it plays.
- [ ] **Playlists → Import:** Try a Spotify playlist link, a YouTube/SoundCloud playlist link, a desktop `GP1:` share code, or playlist JSON.
- [ ] **Local:** Confirm your phone's songs appear and **Choose Folder** adds another folder.
- [ ] **Offline:** Download two playlists sharing a track, enable airplane mode, and play cached tracks. Remove one playlist's offline copy and verify the shared track still plays. Cancel a download, resume it, then clear **Settings → Offline Cache** and verify the count and size reset.
- [ ] Heart a song and confirm it appears in **Favorites**.
- [ ] Lock the screen and confirm controls and album art appear.
- [ ] Pull down the **Quick Panel** and check the media controls.
- [ ] Unplug headphones or disconnect earbuds and confirm playback pauses.
- [ ] Swipe the mini player left/right to skip tracks, and up to open the full player.
- [ ] Press **Back** in the full player and confirm it returns to the list.
- [ ] Rotate the phone and confirm music keeps playing.
- [ ] Confirm your home-screen wallpaper shows through the glass.

## Screenshots

<p align="center">
  <img src="screenshots/2_favorites.png" width="240" alt="FlyPlayer Android Favorites" />
  <img src="screenshots/3_playlists.png" width="240" alt="FlyPlayer Android Playlists" />
  <img src="screenshots/4_now_playing.png" width="240" alt="FlyPlayer Android Now Playing" />
</p>
