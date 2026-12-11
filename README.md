# Tunebox

A small, fast, native desktop music player for macOS, Linux and Windows.
Written in Rust, audio only, and light on memory (around 90 MB while playing).

![Tunebox home screen](docs/screenshot.jpg)

## Features

- Home, Explore, Search and Library with album art
- Sign in with Google (device-code flow, works with any browser); switch between accounts and channels
- Gapless playback, queue, shuffle and repeat, autoplay when the queue ends
- 10-band equalizer with presets and a built-in limiter
- High-quality audio when your account allows it, with the current quality shown in the player bar
- Like and dislike, artist pages, lazy-loaded playlists
- System media keys and Now Playing (macOS), SMTC (Windows) and MPRIS (Linux)
- Keyboard: <kbd>Space</kbd> play/pause, <kbd>Esc</kbd> close popups

## How it works

- UI: [Slint](https://slint.dev) with its software renderer, so no GPU process
- Audio: [symphonia](https://github.com/pdeljanov/Symphonia) decoding, [rubato](https://github.com/HEnquist/rubato) resampling, [cpal](https://github.com/RustAudio/cpal) output
- Streams are resolved with [yt-dlp](https://github.com/yt-dlp/yt-dlp), which uses [Deno](https://deno.com) as its JavaScript runtime. Both are downloaded once on first run from their official GitHub releases into the app's data folder, checksum-verified, and kept up to date automatically. Nothing needs to be installed by hand.

## Setup

### 1. Create a Google OAuth client (once)

The app signs in with Google's device-code flow, which needs an OAuth client of your own.

1. Open [Google Cloud Console](https://console.cloud.google.com/) and create a project.
2. In **APIs & Services → Library**, enable **YouTube Data API v3**.
3. In **Google Auth Platform → Branding**, choose **External** and fill in the app name, support email, home page and privacy policy links.
4. In **Audience**, click **Publish app**. Apps left in *Testing* must sign in again every 7 days.
5. In **Clients → Create client**, choose **TVs and Limited Input devices**, then **Download JSON**.
6. Save the file as `oauth_client.json` in the repository root. It is git-ignored and is compiled into your build, so your users only ever see "Sign in with Google".

You can use the environment variables `YTM_CLIENT_ID` and `YTM_CLIENT_SECRET` instead of the file.

> For installed apps Google treats the client secret as non-confidential, but keep it out of version control anyway. Until Google verifies your app, users see an "unverified app" screen once (**Advanced → Go to …**), and at most 100 accounts can sign in.

### 2. Build

You need a recent stable [Rust](https://rustup.rs) toolchain.

```sh
cargo run --release
```

On Linux, install the development packages first (Debian/Ubuntu names):

```sh
sudo apt install pkg-config libasound2-dev libdbus-1-dev libfontconfig1-dev libxkbcommon-dev libwayland-dev
```

### 3. Package

```sh
scripts/bundle-macos.sh   # macOS: target/release/Tunebox.app
scripts/build-docker.sh   # Linux x86_64 + Windows x64 in Docker (works from a Mac)
scripts/package.sh        # zips/tarballs into dist/
```

`build-docker.sh` builds inside `rust:1-bookworm`, cross-compiling Windows with MinGW. The Linux build needs glibc 2.35+ (Ubuntu 22.04+, Debian 12+, Fedora 36+). See `packaging/README-beta.txt` for end-user install notes.

## Where things are stored

| | macOS | Linux | Windows |
|---|---|---|---|
| Settings and sign-in | `~/Library/Application Support/tunebox` | `~/.config/tunebox` | `%APPDATA%\tunebox` |
| yt-dlp, Deno | same as settings, `bin/` | `~/.local/share/tunebox/bin` | `%APPDATA%\tunebox\bin` |
| Thumbnail cache | `~/Library/Caches/tunebox` | `~/.cache/tunebox` | `%LOCALAPPDATA%\tunebox` |

Sign-in tokens are stored only on your computer, readable by your user only. To sign out, use the account menu in the app, or delete the settings folder.

## Status

Early beta. Builds are unsigned: on macOS open the app with right-click → Open the first time, and on Windows choose **More info → Run anyway** if SmartScreen warns.

The `docs/` folder hosts the app's home page and privacy policy (GitHub Pages).
