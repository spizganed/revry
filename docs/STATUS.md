# Status and Handoff

This file records the build state of each milestone and the next steps.
The spec is `AGENTS_SPEC.md`. The structure is in `docs/ARCHITECTURE.md`.

## Decisions

- Encode, mux, trim and Shrink use the system FFmpeg 8 libraries through `ffmpeg-next` (ADR 004). Revry does not call NVENC or VA-API through its own FFI.
- V1 packages link the system FFmpeg 8. Older distributions use the Flatpak (ADR 005).
- The license is MIT.
- Google Drive uses OAuth credentials that the user supplies. Revry has no app-owned client.
- The profile field `average_bitrate` is in kbit/s.
- Toolchain: Rust 1.100.0 for the workspace, because `gpui-fast` needs it. The daemon crates keep `rust-version = "1.92"`.
- Dependency versions: `gpui-kit` 0.13, `tray-icon` 0.28 (`ksni` on Linux), `ashpd` 0.14, `pipewire` 0.10.
- CI runs in an `ubuntu:26.04` container, because that release has FFmpeg 8.

## Milestones

| Milestone | State |
|---|---|
| M0 | Done. |
| M1 | Code done. Capture (portal, PipeWire DMA-BUF with SHM fallback, X11 MIT-SHM). The DMA-BUF path (ADR 006) is tested on NVIDIA: sway GLES (DMA-BUF only) to NVENC. The AMD and Intel path (DRM PRIME to VA-API) is built and unit-tested for its pure parts: not tested on hardware. Encode and the replay buffer pass tests with libx264. |
| M2 | Multi-track audio, remux and Shrink done. The AV1 container crop reads the real coded size from the sequence header; the test uses libsvtav1. Not tested on a real VCN4 GPU. |
| M3 | Daemon pipeline, config, allowlist, save cue, hotkeys, tray, IPC and CLI (including `revry shrink`) done. `revry-daemon --synthetic` runs the full loop in the IPC test. Not tested on a real desktop. |
| M4 | Phase 1 done: `revry-ui` window (gpui-kit 0.13.0, GPUI Fast) on Wayland and X11, tokens for 3 themes and 2 type presets, collapsible sidebar, library with cached thumbnails, CPU player (60 fps at 1080p60 HEVC, about 79 % of one core), status footer from `Status` polling, `#[gpui_kit::test]` suite. Needs Rust 1.100 (the workspace pin). Next: phase 2 (trim deck, Save, Shrink, Upload), then the wizard and settings. See `docs/design/ui.md`. |
| M5 | rclone bridge done (tests use a fake rclone). Packaging files pass `desktop-file-validate`, `appstreamcli` and `bash -n`. No package is built. The release workflow has not run. |
| M6 | Not started. |

## Next steps

1. Hardware tests on the PC (CachyOS, KDE Plasma 6.8 Wayland, RTX 2060) that pass: capture probe (DMA-BUF, 62.7 fps), restore token, NVENC encode from real capture, GlobalShortcuts (needs the installed desktop file), tray menu with pause and resume, `revry shrink` with NVENC during recording. Still to run:
   - Real PipeWire per-app capture with one app on each track.
   - X11 key repeat, and the halted state after a portal cancel.
   - The soak test (`docs/test-plans/m3-soak.md`) after the frame rate and CPU fixes. A 32 min run on 2026-12-09 found an uncapped frame rate (about 99 fps at 60 fps config), CPU 6.7 % to 8.6 %, and an RSS growth after pause and resume.
2. Test the VA-API path (DMA-BUF capture and CPU frame upload) on AMD or Intel hardware. Nobody has this hardware now.
3. M4 phase 2: trim deck, Save, Shrink and Upload popovers, then the wizard and settings. Build and test the UI on the PC, because the phone has no GPU display.
4. V1 demo, when V1 is complete: a sample clip that Revry saved while the player moves at random in a game (Path of Exile) or uses Firefox on the desktop, and a screen recording of the whole `revry-ui` app. The UI must be polished before this demo.
5. Release-time packaging steps: create the tag, generate `cargo-sources.json` for the Flatpak, set the AUR sums, add `.SRCINFO`, and run the `cargo packager` and `generate-rpm` builds once.

Known limits:

- If the user pauses and resumes while a portal dialog is open, a second dialog can open.
- xdg-desktop-portal-wlr 0.8.4 stops the stream when Revry renegotiates after the stream starts ("session already has a frame object"). This occurs when an import rejects a modifier. The `test-reject` feature (`REVRY_TEST_REJECT_MODIFIER=<hex>`) forces a rejection to show it.

## Verification commands

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

System packages (Ubuntu 26.04 names) are in `.github/workflows/ci.yml`.
