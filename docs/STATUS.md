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
| M2 | Multi-track audio and remux done (tests pass, no real PipeWire test). Shrink is on the WIP branch. VCN4 AV1 crop metadata is not started. |
| M3 | IPC server and `revry` CLI done. The pipeline, config, allowlist, save cue, hotkeys and tray are on the WIP branch. |
| M4 | Not started. |
| M5 | rclone bridge done (tests use a fake rclone). Packaging files written, not built. The release workflow has not run. |
| M6 | Not started. |

## WIP branch

Branch `wip/m3-daemon-shrink` has one commit with unfinished work. A worker stopped in the middle of it. Nobody has run fmt, clippy or the tests on it.

It contains:
- `crates/revry-core/src/{config,gpu}.rs`: config file and GPU PCI probe.
- `crates/revry-daemon/src/{pipeline,convert,allowlist,cue,hotkey,tray,logger}.rs`: the daemon pipeline and its parts.
- `crates/revry-encode/src/shrink.rs` and `tests/shrink.rs`: the Shrink compressor.
- Changes to the IPC types, the CLI and both workflow files.

To continue, check out the branch and run the checks. Fix the failures, then finish the open items below.

## Next steps

1. Finish the WIP branch. Targets: `revry-daemon --synthetic` runs the full loop with a test pattern and sine audio. `revry clip` returns a file path. An integration test checks the file with `ffprobe`. The Shrink test reaches a 1 MB target.
2. Merge the branch into `main` after the checks pass.
3. On the PC (CachyOS, KDE, RTX 2060), run these hardware tests:
   - `cargo run -p revry-capture --example probe`: portal dialog, restore token, DMA-BUF or SHM path, timestamps.
   - NVENC encode from real capture frames.
   - Real PipeWire per-app capture with one app on each track.
   - GlobalShortcuts on KDE and the tray icon.
   - The 2 h soak test (`docs/test-plans/m3-soak.md` on the WIP branch).
4. Add the VA-API hardware frames path (DMA-BUF import into a `hw_frames_ctx`).
5. Add the VCN4 1080p AV1 crop metadata and its `ffprobe` test (M2).
6. Start M4: `gpui-kit` UI, 3 themes, wizard, settings, editor. Load the `ui-ux` skill first. Build and test the UI on the PC, because the phone has no GPU display.

## Verification commands

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

System packages (Ubuntu 26.04 names) are in `.github/workflows/ci.yml`.
