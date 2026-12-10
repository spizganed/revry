# Contributing

## Pull requests

- Open one pull request for one change.
- Run these checks before you push:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- Use `jiff` for dates and times. Do not add `chrono`.
- Write docs and comments in short, active sentences.
- Update `docs/ARCHITECTURE.md` in the same pull request when you change the structure.

## Build

The toolchain is pinned in `rust-toolchain.toml` (Rust 1.100.0). The build needs the FFmpeg 8 development files, `libclang`, PipeWire and D-Bus headers. The list of Ubuntu 26.04 packages is in the README and in `.github/workflows/ci.yml`. Tests do not need a GPU. The hardware tests are ignored by default. Run them with `cargo test -p revry-encode --test hardware -- --ignored`.

## Desktop test

`tools/desktop-test.sh` runs the release daemon on a real desktop. It plays 3 YouTube videos full screen in your Firefox, saves a clip, shrinks it to 20, 50 and 500 MB, and writes the results and the daemon CPU, memory and GPU load to `/tmp/revry-desk/`. The first run asks for the screen in the portal dialog.

## Code style

- Run `cargo fmt`. Fix all clippy warnings.
- Do not add a dependency without a reason in the pull request.

## GPU profile pull request

Add or change a file in `profiles/gpus/`. The file must match `profiles/gpus/schema.json`. The test `all_profiles_parse` must pass.

Use PCI IDs only for overrides and quirks. The main match uses vendor and generation.

Copy this template into the pull request:

```markdown
### GPU
- Model:
- Vendor and generation:
- PCI ID (`lspci -nn`):
- Driver and version:

### Change
- File:
- Fields changed and why:

### Evidence
- Encoder used (NVENC or VA-API):
- Codec and resolution tested:
- Test length and result:
- Frame-time impact in game (if known):
- Logs or `ffprobe` output:
```
