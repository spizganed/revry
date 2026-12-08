# ADR 004: FFmpeg libraries for encode and mux

Status: accepted

## Context

Revry encodes video on NVIDIA (NVENC) and on AMD and Intel (VA-API). It writes MKV and MP4 files. It trims and mutes tracks by stream copy. Each of these jobs is large. Direct NVENC and VA-API code needs many lines of unsafe FFI for each vendor. A custom Matroska and MP4 muxer is also a large job.

## Decision

`revry-encode` uses the system FFmpeg libraries (`libavcodec`, `libavformat`, `libswscale`). It calls them through the `ffmpeg-next` crate, version 9. This version supports FFmpeg 8 (`libavcodec` 62).

- Encoders: `hevc_nvenc`, `h264_nvenc`, `av1_nvenc` and the `*_vaapi` encoders. `libx264` and `libx265` are for tests and development only.
- Muxing, trim and track mute: `libavformat` with stream copy.
- Color conversion: `libswscale`.

Revry has no direct NVENC or VA-API FFI.

Revry is not an OBS fork. It does not use OBS code or the OBS plugin model. It only links the FFmpeg libraries that OBS and many other programs also use.

## Consequences

- One code path covers NVENC and VA-API. The backend is an encoder name and an option set.
- FFmpeg handles driver quirks that its users have found over many years.
- Tests run on any machine with `libx264`. They need no GPU.
- Revry depends on the system FFmpeg version. Distribution packages must ship FFmpeg 8 or a compatible version. The build needs the FFmpeg development headers and `libclang`.
- Some live encoder limits (for example `NV_ENC_CAPS_NUM_MAX_BFRAMES`) are not visible through FFmpeg. The runtime probes them in a different way, or it opens the encoder and checks the result.
- The FFmpeg build decides which encoders exist. A build without NVENC or VA-API cannot use that backend. The encoder then falls back to the next candidate.
- FFmpeg is LGPL or GPL, depending on the build. Revry links it dynamically and does not ship it in the source tree.
