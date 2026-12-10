<p align="center">
  <img src="assets/icons/hicolor/256x256.png" alt="Revry icon" width="128">
</p>

<h1 align="center">Revry</h1>

<p align="center">Instant-replay clip recorder for Linux.</p>

<p align="center">
  <a href="https://github.com/spizganed/revry/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/spizganed/revry"></a>
  <a href="https://github.com/spizganed/revry/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/spizganed/revry/actions/workflows/ci.yml/badge.svg"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
</p>

<p align="center">
  <img src="docs/media/library.png" alt="The Revry clip library" width="800">
</p>

Revry keeps the last minutes of your screen in a ring buffer in RAM. You press a key and Revry saves the buffer as a clip. A background daemon records. The desktop app starts on demand and costs nothing when closed.

## Features

- Hardware encoding with NVENC (NVIDIA) and VA-API (AMD, Intel) through the system FFmpeg libraries.
- Capture on Wayland (xdg-desktop-portal and PipeWire, with zero-copy DMA-BUF import) and on X11.
- Per-app audio tracks: Game, Comms, Mic and Background.
- MKV clips by default. Fragmented MP4 is an option.
- Lossless video trim with stream copy. Save mixes the audio tracks, at the levels you set, into one "Mix" track.
- Shrink to a target size: presets for the Discord limits (20 MB free, 50 MB Nitro Basic, 500 MB Nitro) and a custom size. The result is H.264 with one mixed audio track, so it plays in Discord, browsers and phones.
- Clip library with thumbnails and a player.
- First-launch wizard and a settings page.
- Upload to your own cloud or NAS through `rclone`.
- Share a link: Litterbox (1 h to 72 h, up to 1 GB) or Catbox (permanent, up to 200 MB). No account.
- Tray icon, global hotkey and a save sound. No in-game overlay.
- Three themes.

## Screenshots

| | |
| --- | --- |
| ![Clip editor](docs/media/editor.png) | ![Settings](docs/media/settings.png) |
| ![First-launch wizard](docs/media/wizard.png) | ![Upload](docs/media/upload.png) |

## Install

Revry has no released packages yet. Build it from source.

The packaging files are in `packaging/linux/`. They cover AppImage, `.deb`, `.rpm`, Flatpak and two AUR packages (`revry-bin` and `revry-git`).

Revry needs FFmpeg 8 (`libavcodec` 62). The packages that Revry needs at run time:

- Ubuntu 26.04: `libavcodec62`, `libavformat62`, `libswscale9`, `libpipewire-0.3-0t64`, `libva2`, `xdg-desktop-portal`. Add `rclone` for upload.
- Arch and CachyOS: `ffmpeg` (8 or newer), `pipewire`, `libva`, `xdg-desktop-portal`. Add `rclone` for upload.

## Build from source

`rust-toolchain.toml` pins Rust 1.100.0. `rustup` installs it on the first build.

Ubuntu 26.04 build packages:

```sh
sudo apt-get install build-essential pkg-config clang libclang-dev \
  ffmpeg libavcodec-dev libavformat-dev libavutil-dev libswscale-dev \
  libswresample-dev libavfilter-dev libavdevice-dev \
  libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev libdrm-dev \
  libasound2-dev libx11-dev libxcb1-dev libxcb-shm0-dev libxcb-randr0-dev \
  libfontconfig-dev libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev \
  libwayland-dev libx11-xcb-dev libxcb-xkb-dev libva-dev
```

Build and run:

```sh
cargo build --release
./target/release/revry-daemon &
./target/release/revry ui
```

The release build writes `revry`, `revry-daemon` and `revry-ui` to `target/release/`. Keep the three files in one folder.

## Usage

Press `Alt+F10` to save a clip. The default folder is `~/Videos/Revry`.

```sh
revry clip                       # save the buffer as a clip
revry status                     # show the daemon status
revry pause                      # stop buffering
revry resume                     # start buffering again
revry shrink clip.mkv --target 25   # shrink a clip to 25 MB or less
revry ui                         # open the desktop app
```

Some compositors have no `GlobalShortcuts` portal. In that case, bind `revry clip` to a key in the compositor.

## Configuration

Revry reads `$XDG_CONFIG_HOME/revry/config.toml` (usually `~/.config/revry/config.toml`). A missing file or key gives the default. The settings page of the app edits the same file.

```toml
save_dir = "~/Videos/Revry"
container = "mkv"          # or "mp4"
audio_split = true
save_cue = true
notify = false
buffer_seconds = 120

[capture]
mode = "desktop"           # or "allowlist" with apps = ["game"], or "manual"
monitor = "active"

[hotkey]
save_clip = "Alt+F10"

[encode]
codec = "hevc"             # h264, hevc or av1
rate_control = "vbr"
bitrate_kbps = 40000
```

The GPU profiles in `profiles/gpus/` set the encoder defaults. The `[encode]` table replaces single values.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). The design is in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Common questions are in [FAQ.md](FAQ.md).

## License

Revry uses the [MIT license](LICENSE).
