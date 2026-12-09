# ADR 006: DMA-BUF import for the hardware encoders

Status: accepted

## Context

Some compositors give only DMA-BUF buffers (sway with the GLES renderer and xdg-desktop-portal-wlr offer no SHM). Revry used to renegotiate to SHM. That failed on these compositors, and a CPU copy of every frame costs time on the GPU path. The spec (M1) asks for DMA-BUF with an SHM fallback and zero copy where possible. OBS (linux-pipewire) offers DMA-BUF formats with a modifier list that its GL context can import, and SHM formats without modifier.

## Decision

- The capture offers DMA-BUF formats with the modifiers that the encoder GPU can import (mandatory choice, `DONT_FIXATE`), then SHM formats. It asks for `SPA_DATA_DmaBuf` only for a format with a modifier. When an import fails, the capture drops that modifier and negotiates again. With no modifier left, it is SHM only.
- NVIDIA: DMA-BUF to `EGLImage` on the EGL device of the GPU, a GL blit to an RGBA8 texture, `cuGraphicsGLRegisterImage`, `cuMemcpy2D` into a CUDA frame of the FFmpeg CUDA device, then `*_nvenc`. The blit step exists because CUDA cannot map an `EGLImage` of an arbitrary DMA-BUF modifier directly. The modifiers come from `eglQueryDmaBufModifiersEXT` with `external_only` false.
- AMD and Intel: DRM PRIME frame, `hwmap` to VA-API, `scale_vaapi=format=nv12`, `*_vaapi`. Not tested on hardware.
- `libEGL` and `libcuda` load with `dlopen`, so the binary runs without NVIDIA. If no importer opens, the capture is SHM only.
- Unsafe code stays in small modules, one for each importer (`gpu/egl.rs`, `gpu/cuda.rs`, `gpu/vaapi.rs`).
- Shrink keeps its CPU path.

## Consequences

- A DMA-BUF-only compositor works. The path to the encoder has one GPU copy (blit) and one CUDA copy; there is no CPU copy.
- The PipeWire buffer is held until the import is complete. The producer has fewer free buffers during that time.
- The format is 8-bit RGB only. No HDR, no cursor compositing.
- The VA-API path can differ from the FFmpeg `kmsgrab` example on real drivers. A test on AMD or Intel hardware must come first.
