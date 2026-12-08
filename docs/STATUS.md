# Status and Handoff

This file records the build state of each milestone and the next steps.
The spec is `AGENTS_SPEC.md`. The structure is in `docs/ARCHITECTURE.md`.

## Decisions

- Encode, mux, trim and Shrink use the system FFmpeg 8 libraries through `ffmpeg-next` (ADR 004). Revry does not call NVENC or VA-API through its own FFI.
- V1 packages link the system FFmpeg 8. Older distributions use the Flatpak (ADR 005).
- The license is MIT.
- Google Drive uses OAuth credentials that the user supplies. Revry has no app-owned client.
- The profile field `average_bitrate` is in kbit/s.
- Dependency versions: `gpui-kit` 0.13, `tray-icon` 0.28 (`ksni` on Linux), `ashpd` 0.14, `pipewire` 0.10.
- CI runs in an `ubuntu:26.04` container, because that release has FFmpeg 8.

## Milestones

| Milestone | State |
|---|---|
| M0 | Done. |
| M1 | Code done. Capture (portal, PipeWire DMA-BUF with SHM fallback, X11 MIT-SHM) is not tested on hardware. Encode and the replay buffer pass tests with libx264. VA-API encode needs a hardware frames context from the DMA-BUF path. |
| M2 | Multi-track audio, remux and Shrink done. The AV1 container crop reads the real coded size from the sequence header; the test uses libsvtav1. Not tested on a real VCN4 GPU. |
| M3 | Daemon pipeline, config, allowlist, save cue, hotkeys, tray, IPC and CLI (including `revry shrink`) done. `revry-daemon --synthetic` runs the full loop in the IPC test. Not tested on a real desktop. |
| M4 | Not started. |
| M5 | rclone bridge done (tests use a fake rclone). Packaging files pass `desktop-file-validate`, `appstreamcli` and `bash -n`. No package is built. The release workflow has not run. |
| M6 | Not started. |

## Next steps

1. On the PC (CachyOS, KDE, RTX 2060), run these hardware tests:
   - `cargo run -p revry-capture --example probe`: portal dialog, restore token, DMA-BUF or SHM path, timestamps.
   - NVENC encode from real capture frames.
   - Real PipeWire per-app capture with one app on each track.
   - GlobalShortcuts on KDE, X11 key repeat, and the tray icon (also the halted state after a portal cancel).
   - `revry shrink` with NVENC.
   - The 2 h soak test: `docs/test-plans/m3-soak.md`.
2. Add the VA-API hardware frames path (DMA-BUF import into a `hw_frames_ctx`). Until then, AMD and Intel cannot encode, and Shrink returns `NoEncoder` there. Nobody has AMD or Intel hardware to test it.
3. Add the live NVENC capability probe (the TODO in `revry_core::gpu::resolve_profile`).
4. Start M4: `gpui-kit` UI, 3 themes, wizard, settings, editor. Load the `ui-ux` skill first. Build and test the UI on the PC, because the phone has no GPU display.
5. Release-time packaging steps: create the tag, generate `cargo-sources.json` for the Flatpak, set the AUR sums, add `.SRCINFO`, and run the `cargo packager` and `generate-rpm` builds once.

Known limit: if the user pauses and resumes while a portal dialog is open, a second dialog can open.

## Verification commands

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

System packages (Ubuntu 26.04 names) are in `.github/workflows/ci.yml`.
