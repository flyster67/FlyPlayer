# FlyPlayer for Android

The FlyPlayer Android APK port was contributed by [@idanknafo](https://github.com/idanknafo).

## Downloads

| APK | Approximate size | Use |
| --- | ---: | --- |
| [FlyPlayer.apk](https://github.com/flyster67/FlyPlayer/releases/latest/download/FlyPlayer.apk) | 2.70 MiB | Size-optimized release; recommended for normal use. |
| [FlyPlayer-backup.apk](https://github.com/flyster67/FlyPlayer/releases/latest/download/FlyPlayer-backup.apk) | 18.04 MiB | Unoptimized fallback if search or playback fails, or the app closes unexpectedly. |

Prebuilt APKs are hosted on GitHub Releases rather than tracked in git. The backup APK is the same app without size optimizations; it is larger and a little slower, and can be installed over the optimized release.

## Features

- Search and play YouTube and SoundCloud tracks, or paste a track link directly into the search box.
- Browse local music and add another folder with **Choose Folder**.
- Save Favorites and manage playlists. Import Spotify, YouTube, or SoundCloud playlist links, desktop `GP1:` share codes, or playlist JSON.
- Use lock-screen controls and album art, Quick Panel media controls, and automatic pause when headphones or earbuds disconnect.
- Swipe the mini player to skip tracks or open the full player; playback continues when the phone rotates.
- See your home-screen wallpaper through the glass interface.

## Install (Samsung Galaxy)

These steps follow [INSTALL.txt](INSTALL.txt).

1. Download **FlyPlayer.apk** using the link above.
2. If Auto Blocker is on, turn it off: **Settings → Security and privacy → Auto Blocker → Off**.
3. Open **My Files** and tap **FlyPlayer.apk**. You can install over an older FlyPlayer installation; Favorites and playlists are kept.
4. If prompted, allow **Install unknown apps** for My Files, then tap **Install**.
5. Turn **Auto Blocker back on**. FlyPlayer keeps working.
6. Open FlyPlayer and allow **Music and audio** and **Notifications**.

If search or playback fails, or the app closes on its own, download **FlyPlayer-backup.apk** and repeat the installation steps over the existing app.

## Test checklist

- [ ] **YouTube:** Search for a song, tap it, and confirm it plays.
- [ ] **SoundCloud:** Search for a song and play it. Go+ tracks are subscriber-only; FlyPlayer should show an error and skip to the next track.
- [ ] Paste a YouTube or SoundCloud link into the search box and confirm it plays.
- [ ] **Playlists → Import:** Try a Spotify playlist link, a YouTube/SoundCloud playlist link, a desktop `GP1:` share code, or playlist JSON.
- [ ] **Local:** Confirm your phone's songs appear and **Choose Folder** adds another folder.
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
