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

Download packages for `v0.1.0` from [GitHub Releases](https://github.com/spizganed/revry/releases/latest) (verify with `SHA256SUMS`):

- **AppImage** (`Revry-0.1.0-x86_64.AppImage`): `chmod +x Revry-0.1.0-x86_64.AppImage` and run it (or double-click).
- **Ubuntu 26.04 / Debian** (`.deb`): `sudo apt install ./revry_0.1.0_amd64.deb`
- **Fedora 43+** (`.rpm`): enable [RPM Fusion](https://rpmfusion.org/Configuration) (`rpmfusion-free` and `rpmfusion-nonfree`) for `ffmpeg-libs`, then `sudo dnf install ./revry-0.1.0-1.x86_64.rpm`. (Fedora 43–44 ship FFmpeg 8 / `libavcodec.so.62`; Fedora 45+ ships FFmpeg 9 / `libavcodec.so.63`, which requires building from source or using the Flatpak/AppImage.)
- **Arch / CachyOS (AUR)**: install `revry` (the release, built from source) or `revry-git` (the main branch) from `packaging/linux/aur/` or your AUR helper. Arch has FFmpeg 9, so the prebuilt tarball does not run there; the AppImage does.
- **Tarball** (`revry-0.1.0-x86_64-linux.tar.gz`, needs FFmpeg 8): extract `revry`, `revry-daemon`, and `revry-ui` into one folder on your `PATH` (for example `~/.local/bin` or `/usr/local/bin`). If you install `revry-daemon.service` to `~/.config/systemd/user/`, update `ExecStart=/usr/bin/revry-daemon` to match where you placed `revry-daemon`.

A Flatpak manifest is in `packaging/linux/flatpak/` (requires generating `cargo-sources.json` from `Cargo.lock`). Inside the Flatpak sandbox, `rclone` is not bundled (Litterbox/Catbox HTTP sharing still works) and `save_dir` is limited to `~/Videos/Revry` unless granted via `flatpak override --filesystem=... dev.revry.Revry`.

Revry needs FFmpeg 8 (`libavcodec` 62). The packages that Revry needs at run time:

- Ubuntu 26.04: `libavcodec62`, `libavformat62`, `libavfilter11`, `libavutil60`, `libswscale9`, `libswresample6`, `libpipewire-0.3-0t64`, `libasound2t64`, `libxkbcommon0`, `libxkbcommon-x11-0`, `libxcb1`, `libva2`, `libdrm2`, `libfontconfig1`, `libfreetype6`, `libwayland-client0`, `xdg-desktop-portal`. Add `rclone` for upload.
- Fedora 43+: `ffmpeg-libs` (RPM Fusion free), `pipewire-libs`, `alsa-lib`, `libva`, `libdrm`, `libxkbcommon`, `libxkbcommon-x11`, `libxcb`, `libwayland-client`, `fontconfig`, `freetype`, `xdg-desktop-portal`. Add `rclone` for upload.
- Arch and CachyOS: `ffmpeg` (8 or newer), `pipewire`, `libva`, `libxkbcommon`, `libxkbcommon-x11`, `xdg-desktop-portal`. Add `rclone` for upload.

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
revry doctor                        # print a paste-ready system report
revry ui                            # open the desktop app
```

## Save key per desktop

- KDE Plasma: the `GlobalShortcuts` portal binds `Alt+F10`. Change it in the system shortcut settings.
- GNOME: the portal binds the key. It needs `gnome-control-center`. Without it, bind `revry clip` in Settings > Keyboard. GNOME uses `Alt+F10` for "Toggle maximization" by default and takes the key first. Pick another key in Revry, or remove that shortcut in Settings > Keyboard > Keyboard Shortcuts > Windows.
- Hyprland: add `bind = ALT, F10, global, dev.revry.Revry:save-clip` to `hyprland.conf`.
- sway: add `bindsym Alt+F10 exec revry clip` to the sway config. sway has no `GlobalShortcuts` portal.
- X11: Revry grabs the key itself.
- Other desktops: bind `revry clip` in the desktop shortcut settings. Or set `evdev = true` under `[hotkey]` and join the `input` group. Revry then reads the key from `/dev/input/event*`.

When no key is bound, `revry-ui` shows "Save key not bound" and the bind line for your desktop. `revry doctor` shows the `GlobalShortcuts` state.

## Configuration

Revry reads `$XDG_CONFIG_HOME/revry/config.toml` (usually `~/.config/revry/config.toml`). A missing file or key gives the default. The settings page of the app edits the same file.

```toml
save_dir = "~/Videos/Revry"
container = "mkv"          # or "mp4"
audio_split = true
save_cue = true
notify = false
# profile = "turing"       # optional: override auto-detected GPU profile generation
# buffer_seconds = 120     # optional: defaults to the GPU profile's recommended length

[capture]
mode = "desktop"           # or "allowlist" with apps = ["game"], or "manual"
monitor = "active"

[hotkey]
save_clip = "Alt+F10"
# evdev = false            # optional: opt-in /dev/input/event* fallback

[encode]
# Omitted keys inherit from the resolved GPU profile.
codec = "hevc"             # h264, hevc or av1
rate_control = "vbr"       # cqp, vbr or cbr
bitrate_kbps = 40000
# quality = 24             # CQP value or VBR target quality (lower is better)
# preset = "p4"            # NVENC preset p1..p7 (ignored by VA-API)
# b_frames = 2
# keyframe_interval_sec = 2
# fps = 60
```

The GPU profiles in `profiles/gpus/` set the defaults for `buffer_seconds` and `[encode]`. Any key you omit inherits from the resolved profile; keys you set override it.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). The design is in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Common questions are in [FAQ.md](FAQ.md).

## License

Revry uses the [MIT license](LICENSE).
