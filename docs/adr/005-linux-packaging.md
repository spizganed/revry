# ADR 005: Linux packaging and FFmpeg

Status: accepted

## Context

`revry-encode` links the system FFmpeg libraries (ADR 004). The version is FFmpeg 8 (`libavcodec` 62). Only new distributions ship it: Ubuntu 26.04, Fedora 43 and later, Arch and CachyOS. An older LTS has FFmpeg 6 or 7. A binary built on an old LTS runs on more `glibc` versions, but it cannot link FFmpeg 8 there.

## Decision

V1 builds on Ubuntu 26.04 and links the system FFmpeg 8, PipeWire and libva dynamically. Revry does not bundle FFmpeg.

- The release workflow runs only on tags `v*`. It builds in an `ubuntu:26.04` container.
- Outputs: AppImage and `.deb` (cargo-packager), `.rpm` (cargo-generate-rpm), a tarball for the AUR `revry-bin` package.
- Arch and CachyOS use the AUR packages `revry-bin` and `revry-git`. They depend on `ffmpeg>=8`.
- Flatpak uses the `org.freedesktop.Platform.ffmpeg-full` extension, so the host FFmpeg does not matter there.
- `.deb` and `.rpm` list the FFmpeg 8 soname. The package manager refuses to install on a system without it.
- The AppImage does not bundle FFmpeg either. It runs on distributions with FFmpeg 8 and `glibc` 2.43 or newer.

## Trade-off

- Pro: one build, no FFmpeg license duties (LGPL or GPL), no codec patent duties, small packages, security fixes come from the distribution.
- Con: users on an older LTS cannot use the native packages. They use the Flatpak.
- Con: the AppImage is less universal than its name says.

## Later

If users on old LTS releases ask for a native build, bundle a minimal FFmpeg 8 (LGPL, dynamic, only the NVENC, VA-API, Matroska and MP4 parts) in the AppImage and build on an older runner. This is a separate ADR.

## Unverified

- cargo-packager 0.11 key names in `packaging/linux/Packager.toml` are not tested here. Run `cargo packager` once on a release candidate.
- The `ffmpeg-full` extension version in the Flatpak manifest must provide FFmpeg 8. If the 25.08 extension has FFmpeg 7, use the 26.08 runtime.
