# ADR 002: GPUI kit for the GUI

Status: proposed

## Context

Revry needs a native GPU-accelerated GUI in pure Rust. Web engines, Electron, Tauri and Flutter are not allowed.

## Decision

Use `gpui-kit` 0.12 for `revry-ui`. The `gpui-fast` variant is experimental. Pin exact versions in `Cargo.toml` and in the lock file.

The exact crate names and feature flags are still to verify. M0 adds no GUI dependency. Verify them before milestone M4.

## Consequences

- A GPUI upgrade can break the UI. Upgrade on purpose, not by range.
- `revry-ui` stays a separate binary. The daemon does not link GPUI.
