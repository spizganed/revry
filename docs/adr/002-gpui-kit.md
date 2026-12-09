# ADR 002: GPUI Kit for the GUI

Status: accepted

## Context

Revry needs a native GPU-accelerated GUI in pure Rust. Web engines, Electron, Tauri and Flutter are not allowed.

## Decision

Use `gpui-kit` 0.13.0 with the GPUI Fast engine for `revry-ui`:

```toml
[dependencies]
gpui-kit = { version = "=0.13.0", default-features = false, features = ["gpui-fast", "component", "assets", "x11"] }

[dev-dependencies]
gpui-kit = { version = "=0.13.0", default-features = false, features = ["gpui-fast", "component", "assets", "x11", "test-support"] }
```

Verified facts (2026-12-09):

- The umbrella crate is `gpui-kit`. It re-exports GPUI at its root (`use gpui_kit::*`), `gpui_kit::component` (crate `gpui-component` 0.13.0), `gpui_kit::base` (`gpui-base` 0.13.0) and `gpui_kit::assets` (`gpui-kit-assets` 0.13.0, the Lucide icons).
- Feature `gpui-fast` selects `gpui-fast` 0.1.22 and `gpui-fast-platform` 0.1.22 (Wayland always on, `x11` adds X11). The default features select the upstream engine (`gpui-pre` 0.3.16) instead. With `default-features = false` the `gpui-pre` engine crate is not built. Some small `gpui-pre-*` utility crates (`gpui-pre-util`, `gpui-pre-sum-tree`) are still built: GPUI Fast uses them.
- Feature `test-support` enables `#[gpui_kit::test]` and `gpui_kit::test` (headless windows, `TestWindowExt` queries, clicks and keys).
- A window opens and renders on Wayland (headless sway) and on X11 (Xvfb) on the PC (CachyOS, RTX 2060).
- Toolchain: `gpui-fast` 0.1.22 uses `std::mem::DropGuard`, which is stable from Rust 1.100. `gpui-pre-util` uses `slice::as_array` (stable from 1.93). Rust 1.92 cannot build `revry-ui` with either engine. `rust-toolchain.toml` pins 1.100.0 for the workspace. `revry-ui` sets `rust-version = "1.100"`. The other crates keep `rust-version = "1.92"`.
- Window Composition (native child surfaces under GPUI overlays) is opt-in in GPUI Fast. It hosts a native view; it has no video presenter. Player v1 does not use it: see `docs/design/ui.md`.

GPUI Fast is experimental. It is chosen because its retained mode redraws only the views that changed. The player redraws the stage at the video frame rate, and the sidebar must not cost CPU then.

## Consequences

- `gpui-kit` makes a breaking release each week. Upgrade on purpose, never by range. Keep the `=` pin and the lock file.
- Validate each upgrade with the `#[gpui_kit::test]` suite (`cargo test -p revry-ui`) and the screenshots in `docs/design/ui.md`.
- `revry-ui` stays a separate binary. The daemon does not link GPUI.
- The UI binary embeds its fonts (Ubuntu, Cascadia Mono, Inter, JetBrains Mono, about 3.2 MB), because many systems do not have them.
