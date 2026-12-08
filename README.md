# Revry

Revry is an instant-replay recorder for Linux. It keeps the last minutes of your screen in a ring buffer. You press a key and Revry saves the clip.

Status: early scaffold (milestone M0). The capture and encode code does not exist yet.

## Features (planned)

- Hardware encoding: NVENC (NVIDIA) and VA-API (AMD, Intel).
- Wayland and X11 capture through `xdg-desktop-portal` and PipeWire.
- Per-app audio tracks (game, voice, microphone, background).
- MKV by default. Lossless trim and track mute in under one second.
- No in-game overlay. A short audio chime confirms each save.
- Local-first storage. Cloud upload is opt-in and uses your own accounts.

## Parts

| Crate | Purpose |
| --- | --- |
| `revry-core` | Config, GPU profiles, profile resolver |
| `revry-capture` | Screen capture |
| `revry-audio` | Per-app audio capture |
| `revry-encode` | Encoders, ring buffer, remux |
| `revry-cloud` | `rclone` upload bridge |
| `revry-cli` | The `revry` command |
| `revry-daemon` | Background daemon and tray |
| `revry-ui` | On-demand GUI |

See `docs/ARCHITECTURE.md`.

## Build

Rust 1.92 or newer is required.

```sh
cargo build --workspace
cargo test --workspace
```

## Install matrix

| Platform | Status |
| --- | --- |
| Linux (AppImage, deb, rpm, AUR, Flatpak) | Planned |
| Windows | Planned for V2 |

## Docs

- `FAQ.md`
- `CONTRIBUTING.md`
- `docs/adr/`
