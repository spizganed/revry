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

## Encode

`revry-encode` uses the system FFmpeg libraries through `ffmpeg-next` (see `docs/adr/004-ffmpeg-libraries.md`). `backend::candidates` turns a GPU profile into an ordered list of encoders with option sets: NVENC for NVIDIA, VA-API for AMD and Intel, the profile codec first, then HEVC, then H.264. A VA-API candidate has a full option set and a minimal set; `Encoder::open` tries each set in order and takes the first that opens. Software encoders (`libx264`, `libx265`) appear only when the caller asks for them. `Encoder` takes CPU frames (NV12 or BGRA), converts them with `libswscale` when the encoder needs a different format, and returns packets with times in microseconds. `ReplayBuffer` keeps these packets in RAM behind a `Mutex`. Each packet has a stream index, so audio tracks can share the ring. Eviction drops whole GOPs and keeps at least `buffer_seconds`, so the buffer always starts at a video keyframe. `snapshot()` copies the packet list; the data is shared through `Arc`, so a save does not block the encoder. `save` writes MKV or fragmented MP4 by stream copy with timestamps from 0. `trim` and `mute_tracks` remux a file by stream copy; a trim starts at the keyframe at or before the in point.

## Capture

`revry-capture` gives one `CaptureSource` with `start(sender)` and `stop`. It sends `CapturedFrame` values (SHM bytes or DMA-BUF fds) over a bounded `crossbeam-channel`. On Wayland it opens a ScreenCast portal session and a PipeWire stream. The stream offers DMA-BUF and SHM formats. A pure function, `select_path`, picks the path for each buffer and renegotiates to SHM when DMA-BUF is not usable (for example `DRM_FORMAT_MOD_INVALID`), so capture never goes black. Without a portal it uses X11 MIT-SHM. Details: `docs/design/capture.md`.

## IPC

The daemon listens on a Unix domain socket. Clients are `revry` and `revry-ui`. The code is in `crates/revry-core/src/ipc.rs`.

- Path: `$XDG_RUNTIME_DIR/revry/daemon.sock`. If the variable is unset, the path is `/tmp/revry-$UID/daemon.sock`. The daemon creates the directory with mode 0700.
- Frame: a `u32` little-endian length, then a `postcard` payload. The maximum payload is 1 MiB. Both sides reject a larger frame.
- Requests: `Clip`, `Status`, `Pause`, `Resume`, `Shutdown`.
- Responses: `Ok`, `Status { buffering, paused, buffer_seconds }`, `Error(String)`.
- The daemon answers each request with one response. One connection can carry many requests.
- The daemon runs one thread for each client. State is behind a `Mutex`.
- At start, the daemon removes an old socket file only if no daemon answers on it. If a daemon answers, the new daemon exits with an error.
- On SIGINT or SIGTERM, the daemon removes the socket and exits.
- If the daemon is not running, `revry` prints an error and exits with code 1.

## Why this design

- The daemon and the UI are separate processes. The UI costs nothing when closed. See `docs/adr/001-split-daemon.md`.
- PCI IDs are for overrides only. New cards in a known generation then work without a code change.
- GPU defaults are data (TOML). The community can fix them in a pull request.
- MKV is the default container. See `docs/adr/003-mkv-default.md`.
