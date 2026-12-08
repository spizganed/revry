# Architecture

Status: M0. Only `revry-core` has code. Other crates are stubs. This file describes the target design.

## Parts

- `revry-core`: config, GPU profile types, profile loader, profile resolver.
- `revry-capture`: capture traits. Linux uses the Wayland portal with PipeWire (DMA-BUF, with a shared-memory fallback) and an X11 path.
- `revry-audio`: per-app audio capture from PipeWire nodes.
- `revry-encode`: hardware encoders (NVENC, VA-API), the ring buffer, and the MKV and MP4 remuxer.
- `revry-cloud`: managed `rclone` bridge for opt-in upload.
- `revry-daemon`: headless process. It owns capture, the buffer, hotkeys, the tray and the IPC server.
- `revry-cli`: the `revry` command. It sends commands to the daemon over IPC.
- `revry-ui`: GUI. It starts on demand and exits when the window closes.

## Flows

Startup:

1. The daemon probes the GPU vendor, generation and encoder limits.
2. `revry-core` resolves a profile from `profiles/gpus/*.toml`.
3. The runtime clamps `b_frames` to the encoder limit (`effective_b_frames`).
4. Capture and encode start and fill the ring buffer.

Clip save:

1. The user presses the hotkey or runs `revry clip`.
2. The daemon flushes the ring buffer to an MKV file.
3. The daemon plays a short chime.

Profile resolve:

1. A PCI ID override match wins.
2. Else the resolver matches vendor and generation.

## Why this design

- The daemon and the UI are separate processes. The UI costs nothing when closed. See `docs/adr/001-split-daemon.md`.
- PCI IDs are for overrides only. New cards in a known generation then work without a code change.
- GPU defaults are data (TOML). The community can fix them in a pull request.
- MKV is the default container. See `docs/adr/003-mkv-default.md`.
