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
