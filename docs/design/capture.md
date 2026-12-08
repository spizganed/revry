# Capture (Linux)

Code: `crates/revry-capture`. Status: M1. The code compiles and the unit tests pass. No test on real hardware yet.

## Parts

- `frame.rs`: `CapturedFrame` and `FrameData`. `FrameData::Shm` holds a copy of the pixels and the row stride. `FrameData::DmaBuf` holds duplicated plane fds, offsets, strides and the DRM modifier. `format` is a DRM fourcc. `pts_ns` is on `CLOCK_MONOTONIC`.
- `diagnostics.rs`: the pure path selection (`select_path`), the SPA-to-DRM format map, and the `Diagnostics` struct.
- `pw_params.rs`: SPA pods for format negotiation, buffer types and the header metadata.
- `wayland.rs`: the ScreenCast portal session and the PipeWire stream.
- `x11.rs`: MIT-SHM capture of the root window.
- `token.rs`: storage of the portal restore token.
- `backend.rs`: the backend choice.
- `lib.rs`: `CaptureSource` (`detect`, `start`, `stop`, `is_running`, `take_error`, `diagnostics`, `report_dmabuf_import_failure`).

## Backend choice

1. If `WAYLAND_DISPLAY` is set and the ScreenCast portal offers monitors, Revry uses Wayland.
2. Else, if `DISPLAY` is set, Revry uses X11.
3. Else, `detect` returns `CaptureError::NoBackend`.

## Wayland flow

1. Revry opens a ScreenCast session with the portal.
2. Revry asks for one monitor, an embedded cursor, and the persist mode "until revoked". If the portal has no embedded cursor mode, Revry hides the cursor and logs a warning.
3. Revry sends the stored restore token, if one exists. The portal then can skip the dialog.
4. The portal returns a new restore token. Revry writes it to `$XDG_CONFIG_HOME/revry/screencast-restore-token` with mode 0600. Revry never logs the token.
5. Revry gets the PipeWire fd and the node id, and connects a stream on that fd.
6. The stream offers two formats. The first format has a mandatory modifier list (LINEAR, then `DRM_FORMAT_MOD_INVALID`). It asks for DMA-BUF. The second format has no modifier. It asks for SHM.
7. When the format is set, Revry asks for DMA-BUF buffers if the format has a modifier. Else Revry asks for MemFd or MemPtr buffers. Revry also asks for the header metadata to get the PTS.
8. For each buffer, `select_path` decides the path. Revry copies SHM data out, or duplicates the DMA-BUF fds.
9. `start` blocks until the stream connects or the portal fails. `stop` quits the PipeWire loop, joins the thread and closes the portal session.
10. If the stream fails after `start` (a stream error, a failed SHM renegotiation, or a buffer that `select_path` marks `Fail`), the thread stores the error and ends. The frame sender drops, so the consumer sees a disconnected channel. The owner reads the cause with `take_error`. `is_running` is then `false`, and `start` can run again.

## Fallback rules

`select_path` holds these rules. Each rule has a unit test.

- A buffer with the corrupted chunk flag is skipped.
- A MemFd or MemPtr buffer uses the SHM path. If it is not mapped or is empty, it is skipped.
- A DMA-BUF buffer causes a renegotiation to SHM in these cases:
  - the consumer called `report_dmabuf_import_failure`,
  - the format has no modifier,
  - the modifier is `DRM_FORMAT_MOD_INVALID` (the known NVIDIA failure).
- The renegotiation sends the SHM format first and the DMA-BUF format second. Thus a producer that has only DMA-BUF still negotiates.
- The stream counts as renegotiated when `update_params` with the SHM-first formats returns success. A producer that keeps its DMA-BUF format sends no new Format param, so Revry does not wait for one. If `update_params` fails, the capture stops with an error.
- After the renegotiation, Revry does not renegotiate again. A usable DMA-BUF buffer (explicit modifier, no import failure) passes through. A DMA-BUF buffer that is still not usable is copied out on the SHM path if PipeWire mapped it (`MAP_BUFFERS`) and the modifier is LINEAR, implicit or missing. Else the capture stops with an error. Revry never sends a frame that it knows is black.
- Other data types are skipped.

A skipped buffer sends no frame. The consumer keeps the last good frame, so the output does not go black. When the frame channel is full, Revry drops the frame and does not block the PipeWire loop. When the consumer drops the channel, the capture stops.

## Diagnostics

`Diagnostics` records the backend, the SPA format, the DRM fourcc, the size, the modifier, a flag for `DRM_FORMAT_MOD_INVALID`, the data type and path of the last buffer, the reason, the buffer size, and counts of sent and dropped frames. Revry logs a summary (with the `log` crate) on each format negotiation and when the buffer data type, path or size changes. It does not log for each frame.

## X11 flow

1. Revry connects to `$DISPLAY` and checks the MIT-SHM extension.
2. Revry finds the root visual and the pixmap format. It supports 32 bits per pixel with 8-bit channels (XRGB8888, ARGB8888, XBGR8888, ABGR8888).
3. Revry makes a memfd, maps it, and attaches it to the server with `ShmAttachFd`.
4. A thread calls `ShmGetImage` (ZPixmap) at the set frame rate and copies the image into a `FrameData::Shm` frame. If the thread is late, it does not catch up.
5. About once a second, the thread reads the root window size (`GetGeometry`). On a change, it probes again, clamps the region to the new size (`capture_region`), and attaches a new segment. If `ShmGetImage` fails, the thread also attaches a new segment and tries once more.
6. If that does not help, the thread stores the error and ends. The owner sees a disconnected channel, reads the cause with `take_error`, and can call `start` again.
7. `stop` joins the thread and detaches the segment.

## Not tested on hardware

These parts need a real session (for example CachyOS with KDE Plasma). Use `cargo run -p revry-capture --example probe`.

- The portal dialog, the restore token, and the embedded cursor on KDE, GNOME, Hyprland, Sway and COSMIC.
- DMA-BUF negotiation with the LINEAR and implicit modifiers, on AMD, Intel and NVIDIA.
- The SHM renegotiation after `DRM_FORMAT_MOD_INVALID` and after an import failure.
- The PTS from the header metadata. If it is missing, Revry uses the monotonic clock at dequeue.
- X11 MIT-SHM on a real X server and on XWayland.

## Limits

- Revry has no EGL context, so it cannot query the driver modifiers. It offers LINEAR and the implicit modifier only.
- X11 captures the root window or one region. It does not list RandR monitors yet.
- The SHM path makes one copy for each frame.
