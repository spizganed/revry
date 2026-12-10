# Architecture

Status: M3. Capture, encode, audio, the daemon, the CLI and the cloud bridge have code. `revry-ui` has the library, the player, the status footer, the editor deck, Save and Shrink (M4 phase 2).

## Parts

- `revry-core`: user config, GPU profile types, the built-in profiles, the GPU prober, the profile resolver and the IPC protocol.
- `revry-capture`: capture traits. Linux uses the Wayland portal with PipeWire (DMA-BUF with modifiers that the encoder GPU can import, and shared memory) and an X11 path.
- `revry-audio`: per-app audio capture from PipeWire nodes, track routing and the track mixer.
- `revry-encode`: hardware encoders (NVENC, VA-API), the ring buffer, and the MKV and MP4 remuxer.
- `revry-cloud`: managed `rclone` bridge for opt-in upload.
- `revry-daemon`: headless process. It owns capture, the buffer, hotkeys, the tray and the IPC server.
- `revry-cli`: the `revry` command. It sends commands to the daemon over IPC.
- `revry-ui`: GUI on `gpui-kit` 0.13 (GPUI Fast). It starts on demand and exits when the window closes.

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
2. Else a PCI ID override match of the selected GPU wins. `pick_gpu` selects one GPU of a known vendor: NVIDIA first, then the most VRAM (`mem_info_vram_total`), then the lowest card number. On a hybrid system this selects the discrete GPU.
3. Else the generation that the live encoder probe shows. `revry_encode::probe` (`probe.rs`) opens a 256x256 encoder for H.264, HEVC and AV1 (`*_nvenc` on NVIDIA, `*_vaapi` on AMD and Intel) and closes each at once, so no NVENC session stays open when the recording encoder opens. On NVIDIA it also opens HEVC with 2, then 1 B-frames to find the B-frame limit. FFmpeg does not show `NV_ENC_CAPS_*`, so a failed open is the signal (ADR 004). `EncoderCaps::generation` maps the caps: NVIDIA AV1 is `ada`, HEVC with B-frames is `turing`, HEVC without is `volta_tu117`; AMD AV1 is `rdna3`. Caps that decide nothing, or no result (no GPU, FFmpeg without the encoders), give the vendor baseline (NVIDIA `turing`, AMD `rdna2`, Intel `qsv`). The daemon runs the probe once at start (`pipeline_spec`) and the result stays in the process. It lowers `recommended.b_frames` of the profile to the probed limit, so the recording encoder and Shrink never ask for more. The PCI override and the config key still win over the caps.

## Encode

`revry-encode` uses the system FFmpeg libraries through `ffmpeg-next` (see `docs/adr/004-ffmpeg-libraries.md`). `backend::candidates` turns a GPU profile into an ordered list of encoders with option sets: NVENC for NVIDIA, VA-API for AMD and Intel, the profile codec first, then HEVC, then H.264. A VA-API candidate has a full option set and a minimal set; `Encoder::open` tries each set in order and takes the first that opens. Software encoders (`libx264`, `libx265`) appear only when the caller asks for them. `Encoder` takes CPU frames (NV12 or BGRA), converts them with `libswscale` when the encoder needs a different format, and returns packets with times in microseconds. `Encoder::open_gpu` and `encode_gpu` take `GpuFrame` values from the DMA-BUF importer (see the next paragraph) with the frames context of the first frame as `hw_frames_ctx`. A CPU frame for a VA-API encoder goes up through a VA-API NV12 frames context (`gpu::upload`) first.

`revry-encode::gpu` imports DMA-BUF frames with no CPU copy (ADR 006). `Importer::open(vendor)` loads its libraries with `dlopen` (`libloading`), so the binary also runs without them. `Importer::modifiers(fourcc)` lists the modifiers that it can import. `Importer::import` returns a `GpuFrame` and returns only after the GPU has read the DMA-BUF. NVIDIA (`gpu/cuda.rs`, `gpu/egl.rs`): the EGL device of the CUDA GPU (`EGL_PLATFORM_DEVICE_EXT`) gets a surfaceless desktop GL context. The DMA-BUF becomes an `EGLImage` (`EGL_EXT_image_dma_buf_import_modifiers`). `Gl` keeps up to 8 images with their texture and framebuffer, keyed by the device and inode of each plane buffer, so a PipeWire buffer is imported once and not for each frame (the import is the main driver cost). An image that 300 blits do not use is freed. A GL blit copies it into a plain RGBA8 texture, `cuGraphicsGLRegisterImage` maps that texture, and `cuMemcpy2D` copies it into a CUDA frame (`AV_PIX_FMT_CUDA`, software format `RGB0`) from the CUDA device that FFmpeg creates. NVENC takes the frame as it is and converts RGB to YUV on the GPU. The modifier list comes from `eglQueryDmaBufModifiersEXT`, only entries with `external_only` false (a plain 2D texture target). AMD and Intel (`gpu/vaapi.rs`): the DMA-BUF becomes an `AV_PIX_FMT_DRM_PRIME` frame, and a filter graph `hwmap=derive_device=vaapi,scale_vaapi=format=nv12` gives a VA-API NV12 frame. This path is built and unit-tested for its pure parts, and it is not tested on hardware. `AudioEncoder` encodes one audio track with `libopus` (48 kHz stereo, 20 ms frames, 128 kbit/s by default). Its packets also have times in microseconds. `ReplayBuffer` keeps these packets in RAM behind a `Mutex`. Each packet has a stream index: video is 0, audio tracks follow. Eviction drops whole video GOPs and keeps at least `buffer_seconds`, so the buffer always starts at a video keyframe. Packets of other streams at or after the new keyframe stay, because a video encoder with delay pushes them before the keyframe. `snapshot()` copies the packet list; the data is shared through `Arc`, so a save does not block the encoder. `save` writes MKV or fragmented MP4 by stream copy with timestamps from 0. It drops audio packets that start before the first video keyframe, and writes the track title (`StreamParams.title`) and the language `und` for audio. `trim` and `mute_tracks` remux a file by stream copy and keep the title and the language; a trim starts at the keyframe at or before the in point.

`edit::export` is the clip editor save: a trim and a gain for each audio track in one pass. It reuses the packet selection of `remux` (`mux::Selector`), so the video keeps its stream copy and starts at the keyframe at or before the in point. An audio track with gain 1.0 is a stream copy. Gain 0.0 drops the track. Any other gain decodes the track, resamples it to 48 kHz stereo F32, multiplies each sample by the gain, clamps it to [-1, 1] and encodes it with `AudioEncoder`. The Opus bitrate is the measured bitrate of the source track (codec parameters, else the Matroska `BPS` tag), kept in 64 to 256 kbit/s, else `DEFAULT_AUDIO_BITRATE`. The new track starts at the same output start as the video and keeps the title and the language. `export` writes to a hidden `.<name>.part` file next to the output and renames it on success. On an error or a cancel it removes that file. It fails with `ExportError::Io` if the output exists or is the input. `ExportError::errno()` gives the OS error number of a file system failure. The progress callback gets the output time over the output length of the video, at most 100 times, and 1.0 at the end. The `AtomicBool` is read for each packet.

`shrink` re-encodes a clip to a target size or a CRF (presets: 10 MB Discord, 25 MB, 50 MB, custom MB or CRF; 1 MB is 1 000 000 bytes). For a size target, `plan_bitrate` gives the video bitrate: 97 % of the target, minus the audio, with a floor of 150 kbit/s. A target below the floor is an error (`TargetTooSmall`). The audio tracks stay as stream copies when they use at most a quarter of the budget. Otherwise every track is re-encoded as Opus at 48 kbit/s. No track is dropped. Opus uses VBR, so `shrink` first encodes the audio alone to measure its real size, then sets the video bitrate. `shrink` picks the encoder with `backend::candidates` from the GPU profile. NVENC runs one pass with `rc=vbr` and `multipass=qres`; the slower high-efficiency pass uses `fullres` and preset p7. VA-API runs one pass in VBR mode, because VA-API has no 2-pass mode. The software encoders (tests only) run a real 2-pass with a stats file in a temporary directory. A size target is a hard limit: when the output is still over it, `shrink` encodes the video again, at most 2 times, with the video bitrate scaled to fit the target minus the measured audio and a 95 % margin (`ShrinkReport::retries`). The progress of a retry maps into the rest of the 0..1 range. If the output is still over, or the new bitrate is below the floor, the result is `TargetMissed` and no output file stays. `shrink` decodes with `libavcodec`, writes MP4 (with `faststart`) or MKV, and reports progress from 0.0 to 1.0 through a callback. `shrink` writes to a hidden `.<name>.<pid>.part` file next to the output and renames it on success. On an error or a cancel (`AtomicBool`), it removes only the temporary file, so an existing output stays. `shrink` reads the container frame crop of the input video (for example the AV1 padding rows) and cuts it before scaling, so the output has the displayed size. Each encoder candidate tries its option sets with the Shrink rate control on top. Shrink skips VA-API candidates until the VA-API hardware frames path exists. `shrink::has_encoder(profile, preference)` tells up front whether any candidate can run, and `shrink` fails with `NoEncoder` before it makes a file when none can. `Auto` has no software fallback. The daemon runs Shrink for `Request::Shrink` (`revry shrink <file> --target <MB>`) and writes `<stem>_<N>mb.mp4` next to the input.

## Capture

`revry-capture` gives one `CaptureSource` with `start(sender)` and `stop`. It sends `CapturedFrame` values (SHM bytes or DMA-BUF fds) over a bounded `crossbeam-channel`. On Wayland it opens a ScreenCast portal session and a PipeWire stream. The consumer calls `set_dmabuf_formats` before `start` with the formats and modifiers that its importer can import (`DmaBufFormats`). The stream offers, best first, one DMA-BUF object for each format that has modifiers (the modifier is a mandatory choice with `DONT_FIXATE`, so the producer picks the modifier that it can allocate), then one SHM object without modifier. With no importer, the stream offers SHM only. Each format object has `framerate` 0/1 (variable rate) and `maxFramerate` up to the target `fps`, so the compositor sends at most `fps` frames per second (KWin and xdg-desktop-portal-wlr honor it; the log shows the negotiated value). The stream also drops the frames above `fps` with `FramePacer` before a copy or a buffer hold, for a producer that ignores the cap. The stream asks for `SPA_DATA_DmaBuf` only when the fixed format has a modifier. A DMA-BUF buffer becomes a `FrameData::DmaBuf` with the duplicated fds, the offset and stride of each plane, and the modifier. The frame holds the PipeWire buffer (`BufferHold`) until the consumer has imported it, and the buffer then goes back to the stream through a command to the PipeWire loop. When an import fails, the consumer calls `report_dmabuf_failure(Some(modifier))` (or `None` for all modifiers). The loop removes the modifier from the offer and sends the formats again with `update_params`. With no modifier left, the stream is SHM only. A pure function, `select_path`, picks the path for each buffer (DMA-BUF with a modifier, SHM copy, or skip), so capture never goes black. Before the first portal call, `portal_runtime` registers the process as host app `dev.revry.Revry` (portal Registry), so the dialog names Revry; the installed desktop file is `dev.revry.Revry.desktop`. Without a portal it uses X11 MIT-SHM. Details: `docs/design/capture.md`.

## Audio

`revry-audio` routes app audio into up to four tracks: Game, Comms, Mic and Background. A PipeWire thread watches the registry for app output streams (`Stream/Output/Audio`) and sources, and the `default` metadata for the default source. The pure function `classify` maps each node to a track with `RoutingRules` (serde, with defaults). With splitting off, all apps go to Game and the microphone stays in Mic. The thread opens one capture stream for each routed node (`target.object` = the node serial, F32 48 kHz stereo) and sends `AudioChunk` values over a bounded channel. The pure `Mixer` sums the chunks of each track into 20 ms blocks with pts on `CLOCK_MONOTONIC`, the clock of the video frames. A track without sources gives silence, so each track stays continuous. `AudioEncoder` in `revry-encode` turns each block into Opus packets for the replay buffer. Details: `docs/design/audio.md`.

## IPC

The daemon listens on a Unix domain socket. Clients are `revry` and `revry-ui`. The code is in `crates/revry-core/src/ipc.rs`.

- Path: `$XDG_RUNTIME_DIR/revry/daemon.sock`. If the variable is unset, the path is `/tmp/revry-$UID/daemon.sock`. The daemon creates the directory with mode 0700.
- Frame: a `u32` little-endian length, then a `postcard` payload. The maximum payload is 1 MiB. Both sides reject a larger frame.
- Requests: `Clip`, `Status`, `Pause`, `Resume`, `Shutdown`, `Shrink`, `Info`, `Restart`.
- Responses: `Ok`, `Status { buffering, paused, buffer_seconds, drops }`, `Info(DaemonInfo)`, `Clip(path)`, `Error(String)`. `buffer_seconds` is the content in the buffer now. Both sides use the same version of the enum; there is no version field.
- `Info` reports the GPU (PCI id and vendor), the `recommended` profile (the probe pick, no config key, no `[encode]` overrides), the `active` profile (config key and `[encode]` overrides applied, B-frames clamped), the profile error if any, and the hotkey (`HotkeyInfo`: backend and bound trigger). `Restart` answers `Ok`, then the daemon stops like `Shutdown` and `main` runs `exec` on its own binary with the same arguments, so the process keeps its PID and reads `config.toml` again.
- The daemon answers each request with one response. One connection can carry many requests.
- The daemon runs one thread for each client. State is behind a `Mutex`. `Clip` waits for the save and then answers.
- At start, the daemon removes an old socket file only if no daemon answers on it. If a daemon answers, the new daemon exits with an error.
- On SIGINT or SIGTERM, the daemon removes the socket and exits.
- If the daemon is not running, `revry` prints an error and exits with code 1.

## Daemon

`revry-daemon` owns one `Daemon` value (`crates/revry-daemon/src/lib.rs`), shared by the IPC threads, the controller, the hotkeys and the tray.

Pipeline (`pipeline.rs`), one set of threads for each start:

1. Video source: `CaptureSource` (or, with `--synthetic`, a moving test pattern) sends `CapturedFrame` values over a bounded channel of 3 frames. When the channel is full, the source drops the frame and counts it. Capture never blocks on the encoder.
2. Video encode: the output has a constant frame rate, the profile `fps`. `FramePacer` (`revry-capture`) gives each frame a slot of `1/fps` s from its pts. A frame for a slot that has a frame is dropped before the import, so a fast producer gives at most `fps` frames per second. A slot with no new frame (a static screen: the compositor sends no frames) encodes the last frame again, 2 periods after the slot starts (`GpuFrame::new_ref` for a GPU frame, so a repeat has no copy). Thus the packet count, the clip duration and the frame rate in the file agree, and the muxer writes the encoder rate (Matroska `DefaultDuration`). `convert::to_video_frame` turns an SHM frame (BGRA order or NV12) into a `VideoFrame` with no copy. Other 4-byte orders are reordered into BGRA. A DMA-BUF frame goes to the GPU `Importer` (`convert::to_dmabuf` describes it), the capture buffer goes back to the stream, and the encoder takes the `GpuFrame`. The pipeline opens the importer for the profile vendor before the capture starts and gives the capture its modifiers. A failed import or a failed GPU encoder open makes the capture drop that modifier (all of them if the encoder fails). A switch between DMA-BUF and SHM frames opens the encoder again and clears the buffer. The encoder opens on the first frame, from the profile candidates (hardware, or libx264 with `--synthetic`). When the frame size changes, the buffer clears and the encoder opens again. Packets go to the `ReplayBuffer` as stream 0. An AV1 encoder can code a larger picture than requested (`av1_vaapi` codes 1080 rows as 1088). `Encoder` reads the coded size from the AV1 sequence header (extradata, or the first packet) and calls `StreamParams::set_crop(right, bottom)` with the difference. That adds frame-cropping side data and sets the sample aspect ratio to 1:1. The muxer writes the crop as the MKV `PixelCrop*` or the MP4 crop, so players show the requested size.
3. Audio source: `AudioCapture` (PipeWire), or sine tones with `--synthetic`. Without PipeWire the daemon logs one line and the tracks stay silent.
4. Audio encode: the `Mixer` makes 20 ms blocks for each track. An `AudioEncoder` for each track pushes Opus packets as streams 1 to 4 (1 and 2 with `audio_split = false`). The thread sleeps until a chunk comes or the next block is ready. After 5 silent blocks in a row, a track reuses the last silent packet with a new time and does not encode, so a track with no sound costs almost no CPU.

`pipeline_spec` resolves the profiles once at start (the GPU probe opens real encoders, so it runs once). The active profile takes the config `profile` key, then the `[encode]` overrides (`EncodeOverrides::apply`), then the B-frame clamp to the probed limit. The `recommended` profile uses the same probe result with no key and no overrides. `Daemon` keeps both for `Info`. The hotkey backends write their backend and trigger to a shared `HotkeyInfo` when they bind. `revry-daemon --play-cue` (hidden) plays the chime once and exits; the UI uses it for the cue preview.

Drops are the count of the source and of the capture backend (`Diagnostics::dropped`). The log reports them at most once in 5 s.

On X11, `capture.monitor` (a number from 1) selects the monitor area through RandR (`monitor.rs`). On Wayland the portal dialog selects the monitor, and the daemon logs a warning if the key is set.

Capture modes (config `[capture] mode`):

- `desktop`: the pipeline runs from start.
- `allowlist`: the controller reads `/proc/*/comm` and `argv[0]` every 2 s. The pipeline runs while a listed app runs (`allowlist::any_running`; the compare ignores case and `.exe`).
- `manual`: the daemon starts paused.

The controller thread calls `reconcile` every 500 ms. It starts the pipeline when it is not paused, not halted and the mode wants it, and stops it otherwise. `Pipeline::start` runs on a helper thread that `start_pipeline` polls every 100 ms. The poll stops waiting when the stop flag is set or the state no longer wants a pipeline (pause, halt, allowlist app gone). So SIGTERM, Quit and `revry pause` do not wait for an open portal dialog. The helper ends alone and drops its pipeline. A pipeline that failed or stopped by itself restarts with exponential backoff (`backoff.rs`: 2 s, doubled, at most 300 s). The backoff resets only when the new buffer holds min(`buffer_seconds`, 10) s, or when the user resumes. A pipeline that fails sooner keeps the backoff growing. A portal cancel sets `halted`: no start until the user resumes. `StatusInfo.halted` shows it, `revry status` prints it and the tray shows Resume. Pause and Resume call `reconcile` at once.

The daemon keeps the buffer of the last pipeline as `retained`, with the time it was kept. It sets `retained` before the old pipeline stops. A new `retained` never replaces a fresh longer one. `retained` is cleared when the new pipeline is proven (the same min(`buffer_seconds`, 10) s). A clip uses `retained` when the live buffer is empty, so a clip while paused or during a restart still works. When `retained` is older than `buffer_seconds`, a clip ignores it and returns the empty-buffer error. `StatusInfo.buffer_seconds` counts the live buffer only. `retained_seconds` counts a fresh `retained` buffer. `reserve_clip_path` creates the clip file with `create_new`, so two saves at the same time get different names.

A Shrink job runs in a child process: the daemon starts its own binary with the hidden `--shrink-job` argument (`shrink_job.rs`; `Options::job_exe` replaces the binary in tests). The reason is a use-after-free in libnvcuvid (NVIDIA driver 620): freeing a young NVENC session while another NVENC session is open in the same process crashes, and the daemon records with NVENC. The parent writes one JSON job spec to the child stdin. The child writes JSON lines (`progress`, then `done` or `error`) to stdout. The client thread polls the child every 100 ms. It sends SIGTERM when the daemon stops or the client closes the socket (`recv` with `MSG_PEEK` returns 0). The child sets the shrink cancel flag on SIGTERM, so `shrink()` removes its temporary file. After 10 s the parent sends SIGKILL and removes the `.part` file of the child. On an error, the daemon also removes the output file that `reserve_shrunk_path` made. `shutdown` waits up to 30 s for the active jobs, and a new job after stop is refused.

Desktop parts (not with `--headless`). Each one fails soft with one log line:

- Hotkeys (`hotkey.rs`): on Wayland the `GlobalShortcuts` portal binds `save-clip` with the config key (default `Alt+F10`) as the preferred trigger. On X11 `XGrabKey` grabs the key on the root window. XKB detectable auto-repeat is on, and `PressFilter` triggers once for each physical press. The evdev backend (`hotkey.evdev = true`) reads `/dev/input/event*`. It starts only when the portal and X11 backends fail or the session has neither, so one press never saves two clips. If no backend works, bind `revry clip` in the compositor.
- Tray (`tray.rs`): `tray-icon` with the `ksni` backend (D-Bus StatusNotifierItem, no GTK). Menu: status line, Save clip, Pause or Resume, Open Revry, Open clips folder, Quit.
- Save cue (`cue.rs`): a chime that the code synthesizes (two sine tones, 0.2 s), played with `rodio`. An optional desktop notification (`notify = true`) uses `notify-rust`.

## UI

`revry-ui` is a separate process (ADR 001, ADR 002). Its parts (`crates/revry-ui/src`):

- `tokens.rs`: the only colours, sizes, type sizes and durations. `Look` (theme and type preset) is a GPUI global; `Look::apply` also writes the gpui-kit `Theme`.
- `ui/app.rs` (`RevryApp`): the window content. It owns the clip list, the selection, the daemon state and the sidebar state. Actions (`ui/mod.rs`) carry every command, so each one has a key.
- `ui/stage.rs` (`Stage`): its own entity, so only the stage redraws at the video frame rate. It owns the decoder, the play clock, the transport, the editor (trim, audio mix, format), the running Save or Shrink job and the message. `ui/stage/deck.rs` draws the deck; `ui/stage/jobs.rs` runs the jobs and draws the action strip and the Shrink popover. The stage sends `StageEvent::Created` when a job made a clip.
- `library.rs`: folder scan and the text of rows (pure). `thumbs.rs`: cached PNG thumbnails and durations; two app tasks run it on the GPUI background executor. `media.rs`: FFmpeg probe, thumbnail, audio facts, keyframes, the strip frames and the decoder thread (GPU decode with a copy to memory, else CPU). `edit.rs`: the editor rules (pure): trim, keyframe snap, estimate, Save rules, output names, error text. `daemon.rs`: IPC poll, Resume, Shrink, start of `revry-daemon`, and the footer text (pure). `prefs.rs`: `ui.toml`.

Flows:

1. Start: read `config.toml` (save folder, hotkey) and `ui.toml`, register the bundled fonts, apply the look, open the window.
2. Library: scan the folder, newest first; send each clip to the thumbnail workers. Their results come back over an async channel and update the rows. The poll task checks the folder time each second and scans again on a change.
3. Status: each second a background task sends `Status` and the footer shows the result. A missing socket means "Daemon not running" with Start.
4. Play: selecting a row opens a `Decoder` (one thread). It decodes with NVDEC or VA-API when it can, scales each frame to the picture size on screen and sends BGRA frames as GPUI images into a queue of 6. While a clip plays, the stage asks for each display frame, shows the newest frame that is due and frees old images from the GPU atlas. A seek raises a generation number; frames of an older generation are dropped. Details and measurements: `docs/design/ui.md`.
5. Edit: the same selection starts a loader task (audio tracks, keyframes, strip frames). I, O and the handles set the range; In snaps back to a keyframe. Save runs `revry_encode::export` on the background executor and writes a new file next to the clip. Shrink sends `Request::Shrink` to the daemon. A new file makes the app scan the folder and select it.

## Why this design

- The daemon and the UI are separate processes. The UI costs nothing when closed. See `docs/adr/001-split-daemon.md`.
- PCI IDs are for overrides only. New cards in a known generation then work without a code change.
- GPU defaults are data (TOML). The community can fix them in a pull request.
- MKV is the default container. See `docs/adr/003-mkv-default.md`.

## Cloud and packaging

`revry-cloud` runs `rclone` as a child process with a Revry-owned config file and stdin set to null. It connects OAuth providers by the `config create` and `config update --continue` state machine, and it gives the auth URL to the caller. It adds NAS remotes (SFTP, WebDAV, SMB, S3) with obscured passwords, tests a connection, and uploads a clip with progress. Google Drive needs user-supplied OAuth credentials. Details: `docs/design/cloud.md`.

Linux releases come from `.github/workflows/release.yml` on tags `v*`. They build on Ubuntu 26.04 and link the system FFmpeg 8 dynamically. Files are in `packaging/linux`: cargo-packager (AppImage, deb), rpm metadata, AUR, Flatpak, systemd user unit. See `docs/adr/005-linux-packaging.md`.
