# Architecture

Status: M3. Capture, encode, audio, the daemon, the CLI and the cloud bridge have code. `revry-ui` is a stub.

## Parts

- `revry-core`: user config, GPU profile types, the built-in profiles, the GPU prober, the profile resolver and the IPC protocol.
- `revry-capture`: capture traits. Linux uses the Wayland portal with PipeWire (DMA-BUF, with a shared-memory fallback) and an X11 path.
- `revry-audio`: per-app audio capture from PipeWire nodes, track routing and the track mixer.
- `revry-encode`: hardware encoders (NVENC, VA-API), the ring buffer, and the MKV and MP4 remuxer.
- `revry-cloud`: managed `rclone` bridge for opt-in upload.
- `revry-daemon`: headless process. It owns capture, the buffer, hotkeys, the tray and the IPC server.
- `revry-cli`: the `revry` command. It sends commands to the daemon over IPC.
- `revry-ui`: GUI. It starts on demand and exits when the window closes.

## Flows

Startup:

1. The daemon reads `$XDG_CONFIG_HOME/revry/config.toml`. A missing file or key gives the default.
2. The prober reads the PCI IDs in `/sys/class/drm/card*/device/{vendor,device}`.
3. `revry-core` resolves a profile from the built-in copy of `profiles/gpus/*.toml`.
4. The capture mode controller starts the pipeline. Capture and encode fill the ring buffer.

Clip save:

1. The user presses the hotkey, selects "Save clip" in the tray, or runs `revry clip`.
2. The daemon copies the ring buffer (a snapshot) and writes it to `Revry_YYYY-MM-DD_HH-MM-SS.mkv` in a worker thread.
3. The daemon sends the file path to the client, then plays a short chime.

Profile resolve:

1. The config key `profile` (a generation name) wins.
2. Else a PCI ID override match of the first known GPU wins.
3. Else the resolver takes the baseline generation of the vendor (NVIDIA `turing`, AMD `rdna2`, Intel `qsv`). The live encoder probe (NVENC caps, VA-API attributes) will replace this step; the TODO is in `revry_core::gpu::resolve_profile`.

## Encode

`revry-encode` uses the system FFmpeg libraries through `ffmpeg-next` (see `docs/adr/004-ffmpeg-libraries.md`). `backend::candidates` turns a GPU profile into an ordered list of encoders with option sets: NVENC for NVIDIA, VA-API for AMD and Intel, the profile codec first, then HEVC, then H.264. A VA-API candidate has a full option set and a minimal set; `Encoder::open` tries each set in order and takes the first that opens. Software encoders (`libx264`, `libx265`) appear only when the caller asks for them. `Encoder` takes CPU frames (NV12 or BGRA), converts them with `libswscale` when the encoder needs a different format, and returns packets with times in microseconds. `AudioEncoder` encodes one audio track with `libopus` (48 kHz stereo, 20 ms frames, 128 kbit/s by default). Its packets also have times in microseconds. `ReplayBuffer` keeps these packets in RAM behind a `Mutex`. Each packet has a stream index: video is 0, audio tracks follow. Eviction drops whole video GOPs and keeps at least `buffer_seconds`, so the buffer always starts at a video keyframe. Packets of other streams at or after the new keyframe stay, because a video encoder with delay pushes them before the keyframe. `snapshot()` copies the packet list; the data is shared through `Arc`, so a save does not block the encoder. `save` writes MKV or fragmented MP4 by stream copy with timestamps from 0. It drops audio packets that start before the first video keyframe, and writes the track title (`StreamParams.title`) and the language `und` for audio. `trim` and `mute_tracks` remux a file by stream copy and keep the title and the language; a trim starts at the keyframe at or before the in point.

`shrink` re-encodes a clip to a target size or a CRF (presets: 10 MB Discord, 25 MB, 50 MB, custom MB or CRF; 1 MB is 1 000 000 bytes). For a size target, `plan_bitrate` gives the video bitrate: 97 % of the target, minus the audio, with a floor of 150 kbit/s. A target below the floor is an error (`TargetTooSmall`). The audio tracks stay as stream copies when they use at most a quarter of the budget. Otherwise every track is re-encoded as Opus at 48 kbit/s. No track is dropped. Opus uses VBR, so `shrink` first encodes the audio alone to measure its real size, then sets the video bitrate. `shrink` picks the encoder with `backend::candidates` from the GPU profile. NVENC runs one pass with `rc=vbr` and `multipass=qres`; the slower high-efficiency pass uses `fullres` and preset p7. VA-API runs one pass in VBR mode, because VA-API has no 2-pass mode. The software encoders (tests only) run a real 2-pass with a stats file in a temporary directory. `shrink` decodes with `libavcodec`, writes MP4 (with `faststart`) or MKV, and reports progress from 0.0 to 1.0 through a callback. A cancel flag (`AtomicBool`) stops the job and removes the output file.

## Capture

`revry-capture` gives one `CaptureSource` with `start(sender)` and `stop`. It sends `CapturedFrame` values (SHM bytes or DMA-BUF fds) over a bounded `crossbeam-channel`. On Wayland it opens a ScreenCast portal session and a PipeWire stream. The stream offers DMA-BUF and SHM formats. A pure function, `select_path`, picks the path for each buffer and renegotiates to SHM when DMA-BUF is not usable (for example `DRM_FORMAT_MOD_INVALID`), so capture never goes black. Without a portal it uses X11 MIT-SHM. Details: `docs/design/capture.md`.

## Audio

`revry-audio` routes app audio into up to four tracks: Game, Comms, Mic and Background. A PipeWire thread watches the registry for app output streams (`Stream/Output/Audio`) and sources, and the `default` metadata for the default source. The pure function `classify` maps each node to a track with `RoutingRules` (serde, with defaults). With splitting off, all apps go to Game and the microphone stays in Mic. The thread opens one capture stream for each routed node (`target.object` = the node serial, F32 48 kHz stereo) and sends `AudioChunk` values over a bounded channel. The pure `Mixer` sums the chunks of each track into 20 ms blocks with pts on `CLOCK_MONOTONIC`, the clock of the video frames. A track without sources gives silence, so each track stays continuous. `AudioEncoder` in `revry-encode` turns each block into Opus packets for the replay buffer. Details: `docs/design/audio.md`.

## IPC

The daemon listens on a Unix domain socket. Clients are `revry` and `revry-ui`. The code is in `crates/revry-core/src/ipc.rs`.

- Path: `$XDG_RUNTIME_DIR/revry/daemon.sock`. If the variable is unset, the path is `/tmp/revry-$UID/daemon.sock`. The daemon creates the directory with mode 0700.
- Frame: a `u32` little-endian length, then a `postcard` payload. The maximum payload is 1 MiB. Both sides reject a larger frame.
- Requests: `Clip`, `Status`, `Pause`, `Resume`, `Shutdown`.
- Responses: `Ok`, `Status { buffering, paused, buffer_seconds, drops }`, `Clip(path)`, `Error(String)`. `buffer_seconds` is the content in the buffer now. Both sides use the same version of the enum; there is no version field.
- The daemon answers each request with one response. One connection can carry many requests.
- The daemon runs one thread for each client. State is behind a `Mutex`. `Clip` waits for the save and then answers.
- At start, the daemon removes an old socket file only if no daemon answers on it. If a daemon answers, the new daemon exits with an error.
- On SIGINT or SIGTERM, the daemon removes the socket and exits.
- If the daemon is not running, `revry` prints an error and exits with code 1.

## Daemon

`revry-daemon` owns one `Daemon` value (`crates/revry-daemon/src/lib.rs`), shared by the IPC threads, the controller, the hotkeys and the tray.

Pipeline (`pipeline.rs`), one set of threads for each start:

1. Video source: `CaptureSource` (or, with `--synthetic`, a moving test pattern) sends `CapturedFrame` values over a bounded channel of 3 frames. When the channel is full, the source drops the frame and counts it. Capture never blocks on the encoder.
2. Video encode: `convert::to_video_frame` turns an SHM frame (BGRA order or NV12) into a `VideoFrame` with no copy. Other 4-byte orders are reordered into BGRA. A DMA-BUF frame makes the capture renegotiate to SHM. The encoder opens on the first frame, from the profile candidates (hardware, or libx264 with `--synthetic`). When the frame size changes, the buffer clears and the encoder opens again. Packets go to the `ReplayBuffer` as stream 0.
3. Audio source: `AudioCapture` (PipeWire), or sine tones with `--synthetic`. Without PipeWire the daemon logs one line and the tracks stay silent.
4. Audio encode: the `Mixer` makes 20 ms blocks for each track. An `AudioEncoder` for each track pushes Opus packets as streams 1 to 4 (1 and 2 with `audio_split = false`).

Drops are the count of the source and of the capture backend (`Diagnostics::dropped`). The log reports them at most once in 5 s.

Capture modes (config `[capture] mode`):

- `desktop`: the pipeline runs from start.
- `allowlist`: the controller reads `/proc/*/comm` and `argv[0]` every 2 s. The pipeline runs while a listed app runs (`allowlist::any_running`; the compare ignores case and `.exe`).
- `manual`: the daemon starts paused.

The controller thread calls `reconcile` every 500 ms. It starts the pipeline when it is not paused and the mode wants it, and stops it otherwise. It restarts a pipeline that stopped by itself (capture error) after 2 s, and retries a failed start after 10 s. Pause and Resume call `reconcile` at once. A stopped pipeline keeps its buffer, so a clip while paused still works. A new start begins with an empty buffer.

Desktop parts (not with `--headless`). Each one fails soft with one log line:

- Hotkeys (`hotkey.rs`): on Wayland the `GlobalShortcuts` portal binds `save-clip` with the config key (default `Alt+F10`) as the preferred trigger. On X11 `XGrabKey` grabs the key on the root window. The optional evdev backend (`hotkey.evdev = true`) reads `/dev/input/event*`. If no backend works, bind `revry clip` in the compositor.
- Tray (`tray.rs`): `tray-icon` with the `ksni` backend (D-Bus StatusNotifierItem, no GTK). Menu: status line, Save clip, Pause or Resume, Open Revry, Open clips folder, Quit.
- Save cue (`cue.rs`): a chime that the code synthesizes (two sine tones, 0.2 s), played with `rodio`. An optional desktop notification (`notify = true`) uses `notify-rust`.

## Why this design

- The daemon and the UI are separate processes. The UI costs nothing when closed. See `docs/adr/001-split-daemon.md`.
- PCI IDs are for overrides only. New cards in a known generation then work without a code change.
- GPU defaults are data (TOML). The community can fix them in a pull request.
- MKV is the default container. See `docs/adr/003-mkv-default.md`.

## Cloud and packaging

`revry-cloud` runs `rclone` as a child process with a Revry-owned config file and stdin set to null. It connects OAuth providers by the `config create` and `config update --continue` state machine, and it gives the auth URL to the caller. It adds NAS remotes (SFTP, WebDAV, SMB, S3) with obscured passwords, tests a connection, and uploads a clip with progress. Google Drive needs user-supplied OAuth credentials. Details: `docs/design/cloud.md`.

Linux releases come from `.github/workflows/release.yml` on tags `v*`. They build on Ubuntu 26.04 and link the system FFmpeg 8 dynamically. Files are in `packaging/linux`: cargo-packager (AppImage, deb), rpm metadata, AUR, Flatpak, systemd user unit. See `docs/adr/005-linux-packaging.md`.
