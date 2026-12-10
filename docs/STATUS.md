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
| M4 | Phases 1 to 3 done and seen in a headless session on the PC (screenshots only): window (gpui-kit 0.13.0, GPUI Fast), 3 themes, 2 type presets, library with thumbnails, status footer, player (NVDEC or VA-API at the shown size, about 25 % of one core for 1080p60 HEVC), editor deck (Video & Trim, Audio), Save, Shrink popover (tested with `revry-daemon --synthetic`, libx264). First-Launch Wizard, Settings and Upload popover done: UI tests pass, and the 5 wizard steps, the 6 Settings categories and the Upload popover were seen in a headless X11 session on the PC (fake rclone for the remote list). Not tested on the real KDE desktop. See `docs/design/ui.md`. |
| M5 | rclone bridge done (tests use a fake rclone). Packaging files pass `desktop-file-validate`, `appstreamcli` and `bash -n`. No package is built. The release workflow has not run. |
| M6 | Not started. |

## Next steps

1. Hardware tests on the PC (CachyOS, KDE Plasma 6.8 Wayland, RTX 2060) that pass: capture probe (DMA-BUF, 62.7 fps), restore token, NVENC encode from real capture, GlobalShortcuts (needs the installed desktop file), tray menu with pause and resume, `revry shrink` with NVENC during recording. Still to run:
   - Real PipeWire per-app capture with one app on each track.
   - X11 key repeat, and the halted state after a portal cancel.
   - The full 2 h soak test (`docs/test-plans/m3-soak.md`). A 30 min run on 2026-12-09 passed: 60 fps on a 165 Hz monitor, CPU 2.4 %, `RssAnon` steady at 164 MB after each pause and resume, 0 drops.
2. Test the VA-API path (DMA-BUF capture and CPU frame upload) on AMD or Intel hardware. Nobody has this hardware now.
3. Test the UI on the real KDE desktop: the wizard on a first launch (real PipeWire app list, GlobalShortcuts key), Settings Save with a running daemon, Shrink with NVENC from the popover, the player with a real game clip, and an upload with real rclone. Build and test the UI on the PC, because the phone has no GPU display.
4. V1 demo, when V1 is complete: a sample clip that Revry saved while the player moves at random in a game (Path of Exile) or uses Firefox on the desktop, and a screen recording of the whole `revry-ui` app. The UI must be polished before this demo.
5. Release-time packaging steps: create the tag, generate `cargo-sources.json` for the Flatpak, set the AUR sums, add `.SRCINFO`, and run the `cargo packager` and `generate-rpm` builds once.

Known limits:

- mtty sync does not run on the PC now. Copy files with `rsync -a --exclude target --exclude 'target-*' --exclude local --exclude .git ./ linuxPC:Projects/revry/` before a PC build. The PC `.git` is older than the phone: commit only on the phone.

- If the user pauses and resumes while a portal dialog is open, a second dialog can open.
- xdg-desktop-portal-wlr 0.8.4 stops the stream when Revry renegotiates after the stream starts ("session already has a frame object"). This occurs when an import rejects a modifier. The `test-reject` feature (`REVRY_TEST_REJECT_MODIFIER=<hex>`) forces a rejection to show it.

## Verification commands

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

System packages (Ubuntu 26.04 names) are in `.github/workflows/ci.yml`.
