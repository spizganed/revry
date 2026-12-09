# Revry — Autonomous Engineering & Multi-Agent Specification

**Document Type:** Master Specification & Agent Runbook (SDE/STE Standard)  
**Target:** V1 Linux (Primary — DE-agnostic; reference: CachyOS / KDE Plasma) → V2 Windows  
**Reference Hardware:** NVIDIA RTX 2060 (Turing / GTX 16xx & RTX 20xx+ baseline) + AMD VCN & Intel QSV parity  
**Project Name:** `Revry` (`revry`)

---

## 0. Multi-Agent Execution Model & Automation Rules

This project is built inside **T3 Code** using:
- **Brain / Architect / Orchestrator:** **Antigravity (Gemini 4 Neon — Medium)** *(Note: `High` is the default thinking level in Antigravity; `Medium` is used here for cost/latency balance.)*
- **Worker Subagents:** **Claude CLI (Opus 5.5 / Sonnet 5.5 / Haiku 5.5 on Medium)**

### Worker Routing Policy (For Antigravity)
- **Opus 5.5 (Medium):** Hard systems architecture, zero-copy DMA-BUF/PipeWire/NVENC/VA-API FFI pipelines, custom GPUI Window Composition native video presenter (Wayland subsurface / X11 child window / Win32 HWND + Vulkan/EGL), concurrency/ring-buffer safety, and debugging complex failures.
- **Sonnet 5.5 (Medium):** Standard crate implementation, IPC handlers, `gpui-kit` 0.13 UI views/components, `rclone` bridge, integration tests, and CI/packaging scripts.
- **Haiku 5.5 (Medium):** Boilerplate scaffolding, TOML GPU profiles, `FAQ.md` / `CONTRIBUTING.md` / ADR templates, `cargo fmt` / clippy fixes, and simple unit tests.

### Zero-Manual-Work Bootstrap Rule (`gh` CLI)
The host machine's GitHub CLI (`gh`) is **already authenticated**. During **M0**, the orchestrator/worker MUST handle all Git and GitHub setup automatically without asking the user to run manual commands:
1. Initialize the local Git repo (`git init -b main`).
2. Create `.gitignore` (explicitly ignoring `/local/` and `target/`), `rust-toolchain.toml` (pinning Rust `>= 1.92.0` to satisfy `tray-icon` 0.27 MSRV), and the local-only `local/` scratchpad directory.
3. Commit the initial scaffold + `AGENTS_SPEC.md`.
4. Create the public GitHub repository via `gh repo create revry --public --source=. --remote=origin --push` (check if a repo already exists first).
5. Create GitHub Milestone labels (`M0`–`M6`) and initial tracking issues if helpful.

### Hard Engineering Constraints (Never Violate)
1. **100% Pure Rust — Zero Web Engines & Zero Flutter:** No Electron, CEF, WebView2, Tauri, or Flutter/Dart. Native GPU-accelerated UI (`gpui-kit` 0.13) only.
2. **No OBS Fork:** Do NOT wrap or strip `libobs`. Build a lean, purpose-built capture and encoding pipeline.
3. **No In-Game Overlays (V1 Linux / likely V2 Windows):** Prevents anti-cheat conflicts and X11/Wayland/DE fragmentation. Save confirmation uses a low-latency bundled audio chime (`rodio`) + optional native desktop notification.
4. **Local-First Storage:** No proprietary cloud servers. Clips save directly to a user-chosen local directory (`~/Videos/Revry` default). Cloud/NAS uploads are strictly opt-in using user-owned accounts.
5. **No `chrono` Crate:** Use `jiff` for all date/time operations to stay aligned with `gpui-kit` 0.13 and avoid `RUSTSEC-2026-0543`.
6. **SDE/STE Gate:** No milestone is complete until `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and the milestone's STE verification criteria pass.

---

## 1. Repository Layout & Documentation Standard

```text
revry/
├── .gitignore                  # MUST ignore /local/ and /target/
├── rust-toolchain.toml         # Pins Rust >= 1.92.0 (required by tray-icon 0.27 MSRV)
├── local/                      # Gitignored personal notes, raw benchmarks, scratchpad
├── AGENTS_SPEC.md              # This master specification
├── README.md                   # Quickstart, feature overview, install matrix
├── FAQ.md                      # User-facing FAQ (overlays, DE support, GPUs, MKV, privacy)
├── CONTRIBUTING.md             # PR guide, GPU profile PR template, code style
├── Cargo.toml                  # Rust workspace manifest
├── docs/
│   ├── adr/                    # Architecture Decision Records (001-split-daemon.md, 002-gpui-kit.md, etc.)
│   ├── design/                 # SDE Design Docs (capture, PipeWire audio, IPC, rclone, video surface)
│   └── test-plans/             # STE Verification Plans (unit, integration, 2h soak, DE/GPU matrices)
├── profiles/
│   └── gpus/                   # Community PR-maintained GPU encoder default profiles (*.toml)
│       ├── schema.json
│       ├── nvidia_volta_tu117.toml # GTX 1650 (TU117 — Volta NVENC, b_frames = 0)
│       ├── nvidia_turing.toml  # GTX 1650 Super / 1660 / RTX 20xx (RTX 2060 reference target)
│       ├── nvidia_ampere.toml  # RTX 30xx
│       ├── nvidia_ada.toml     # RTX 40xx+ (AV1 enabled)
│       ├── amd_rdna1.toml      # RX 5000 (VA-API H.264/HEVC; 8-bit/10-bit HEVC)
│       ├── amd_rdna2.toml      # RX 6000 (VA-API H.264/HEVC, no AV1; RX 6400/6500 XT lack HW encoder)
│       ├── amd_rdna3.toml      # RX 7000 (VA-API H.264/HEVC/AV1; VCN4 64×16 align / 1920×1082–1088 pad on 1080p AV1)
│       ├── amd_rdna4.toml      # RX 9000 (VA-API H.264/HEVC/AV1; probe config attributes)
│       └── intel_qsv.toml      # Intel Arc / QuickSync (VA-API)
├── crates/
│   ├── revry-core/             # Config, GPU PCI/capability prober, TOML profile resolver, IPC types
│   ├── revry-capture/          # Capture traits + Linux (Wayland Portal/PipeWire DMA-BUF, X11) & Win (WGC)
│   ├── revry-audio/            # Per-app audio capture (Linux PipeWire nodes; Win WASAPI Process Loopback)
│   ├── revry-encode/           # Hardware encoders (NVENC, VA-API, AMF), ring buffer, MKV/MP4 remuxer, Shrinker
│   ├── revry-cloud/            # Managed rclone bridge (OAuth browser flow + NAS SFTP/WebDAV/SMB/S3)
│   ├── revry-cli/              # Lightweight `revry` CLI binary (`revry clip`, `revry status`, `revry ui`)
│   ├── revry-daemon/           # Always-on headless tray daemon + global hotkeys + rodio save cue + IPC server
│   └── revry-ui/               # On-demand gpui-kit 0.13 GUI (exits completely on window close)
└── packaging/
    ├── linux/                  # .desktop, cargo-packager (AppImage/.deb), cargo-generate-rpm (.rpm), Flatpak, AUR PKGBUILD
    └── windows/                # Inno Setup / NSIS installer script, Winget manifest template
```

---

## 2. System Architecture

### 2.1 Split-Process Model (Zero Idle UI Overhead)
1. **`revry-daemon` (Always-On Headless Service):**
   - Owns screen capture, per-app audio capture, hardware encoding, circular replay buffer (RAM default, optional disk temp), system tray, global hotkey listener, and audio save cue (`rodio`).
   - **Tray Backend (Cross-Platform Cleanliness):** Explicitly scope the pure-Rust D-Bus StatusNotifierItem backend (`ksni`) to Linux so it avoids pulling in GTK 3 / `libappindicator` while keeping V2 Windows builds clean (requires Rust `>= 1.92.0`):
     ```toml
     [dependencies]
     tray-icon = { version = "0.27", default-features = false }

     [target.'cfg(target_os = "linux")'.dependencies]
     tray-icon = { version = "0.27", default-features = false, features = ["ksni"] }
     ```
     *(V2 Windows note: Unlike Linux `ksni`, which owns its own worker thread, Windows `tray-icon` requires a running Win32 message loop on its owning thread.)*
   - Exposes a local IPC server (Unix Domain Socket on Linux; Named Pipe on Windows) using length-prefixed `serde` messages.
   - **Performance Budget (idle/buffering):** `< 150 MB` daemon RAM (excluding user-configured replay buffer) and `< 3%` CPU on reference hardware.
2. **`revry-cli` (Lightweight `revry` Binary):**
   - Ships as the `revry` command-line entrypoint (`revry clip`, `revry status`, `revry pause`, `revry ui`) that sends a fast IPC command to `revry-daemon` and exits immediately. Used for compositor-native keybindings (Sway, Hyprland, COSMIC, GNOME) and scripting.
3. **`revry-ui` (On-Demand Native GUI):**
   - Launched from the tray icon, `revry ui`, or app launcher; connects to `revry-daemon` over IPC.
   - **Terminates its process completely** when the window is closed (`0 MB` UI/GPU memory while gaming).

### 2.2 Capture Modes (Desktop + Per-App)
- **Desktop / Monitor (Default):** Continuously buffers a selected monitor (`Monitor 1`, `Monitor 2`, or `Active Monitor`) so users can clip Discord jokes or browser moments without a game running.
- **Auto-Detect Allowlist:** User selects specific games/apps; daemon monitors running processes/windows and activates the hardware encoder *only* when a whitelisted app is active.
- **Manual:** Pause/resume replay buffer via tray menu, `revry pause`, or hotkey.

### 2.3 Platform Capture & Hardware Encoding
- **Linux (V1 — DE-Agnostic: KDE Plasma, GNOME, Hyprland, Sway, Cosmic, X11):**
  - **Wayland Screen Capture:** `xdg-desktop-portal` (`ashpd`) ScreenCast + PipeWire DMA-BUF zero-copy.
    - **Mandatory Fallback Guardrail:** Real-world NVIDIA ScreenCast capture frequently hits `DRM_FORMAT_MOD_INVALID` (`GL 0x502`), failed direct CUDA external memory imports (requiring an EGL → OpenGL → CUDA hop), or compositors returning `MemFd`/`MemPtr` instead of `SPA_DATA_DmaBuf`. Implement a **first-class `MemFd`/`MemPtr` (SHM) fallback path** and runtime format/modifier diagnostics so capture never black-screens or crashes if DMA-BUF import fails.
  - **X11 Fallback:** XSHM / MIT-SHM capture path.
  - **Global Hotkeys:** Wayland `GlobalShortcuts` portal (`ashpd` with the `global_shortcuts` crate feature enabled) with X11 fallback. Default save keybind: `Alt + F10` (fully customizable).
    - **DE Coverage Guardrail:** Because GNOME < 48, Sway, and COSMIC lack full `GlobalShortcuts` portal support (and Hyprland requires `xdg-desktop-portal-hyprland` + explicit `global` binds), expose `revry clip` (via `revry-cli`) so users can bind it natively in their compositor config, plus an optional `evdev` backend for users in the `input` group.
  - **Per-App Audio:** Native **PipeWire** graph node enumeration. Automatically routes active streams into separate logical tracks:
    - Track 1: Focused Game / App
    - Track 2: Voice Comms (Discord, TeamSpeak, Mumble)
    - Track 3: Microphone
    - Track 4: Background Apps (Browsers/TikTok/YouTube/X, Spotify, System Notifications)
    - *(User can customize routing rules or disable channel splitting.)*
  - **Hardware Encoding (Linux):**
    - **NVIDIA (GTX 16xx / RTX 20xx+):** `NVENC` (`libnvidia-encode`) with zero-copy GPU texture path (or EGL → OpenGL → CUDA / SHM fallback). Runtime prober MUST query `NV_ENC_CAPS_NUM_MAX_BFRAMES` and clamp `b_frames = profile.b_frames.min(max_bframes)` (clamping to `0` on Volta NVENC cards such as GTX 1650 TU117). Only query `NV_ENC_CAPS_SUPPORT_BFRAME_REF_MODE` when enabling B-frames as reference frames.
    - **AMD:** `VA-API` via Mesa (`radeonsi`) for DMA-BUF zero-copy. **Never use proprietary AMF on Linux.**
      - **RDNA1 (RX 5000) & RDNA2 (RX 6000):** Support VA-API H.264/HEVC (no AV1; RX 6400/6500 XT lack hardware encoders).
      - **RDNA3 (RX 7000):** Supports VA-API H.264/HEVC/AV1. **VCN4 1080p AV1 Quirk:** VCN 4.0 enforces 64×16 alignment and pads 1080p AV1 to 1920×1082 (or 1920×1088) with black pixels at the bottom, and AV1 bitstreams lack VUI crop metadata. `revry-encode` MUST either write container-level crop metadata (MKV `PixelCropBottom` / MP4 `clap`) when encoding 1080p AV1 on VCN4, or default 1080p on RDNA3 to HEVC until container cropping is verified in M2 `ffprobe` tests.
      - **RDNA4 (RX 9000) & VA-API Probing Guardrail:** `revry-encode` MUST probe VA-API config attributes and fall back to minimal option sets rather than hard-failing on unsupported controls (e.g., multi-slice options on `av1_vaapi` under Mesa `radeonsi`).
    - **Intel:** `VA-API` (`iHD` / QuickSync).
- **Windows (V2):**
  - **Capture:** Windows Graphics Capture (WGC) / DXGI Desktop Duplication.
  - **Per-App Audio:** WASAPI Process Loopback (`AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS`).
  - **Hardware Encoding:** NVENC, AMD AMF, Intel QSV.

### 2.4 Storage Efficiency, Multi-Track Container & Fast Compression
- **Default Container:** **MKV** (crash-safe during ring-buffer flushes, native multi-track Opus). User can override to fragmented MP4 or WebM in settings; sharing/exporting can auto-remux to MP4 for universal playback.
- **Audio Codec:** **Opus (96–128 kbps per track)** default; AAC optional.
- **Instant Lossless Trimming & Track Muting:** Trimming In/Out points or muting Discord/Browser tracks executes a **stream-copy remux** (zero video re-encoding), completing in **< 1 second**.
- **On-Demand "Shrink / Compress" Popover:** Presets (*10 MB Discord*, *25 MB*, *50 MB*, *Custom target MB / CRF*) running fast GPU 2-pass VBR (with optional slower high-efficiency pass).

### 2.5 Per-GPU Tuned Defaults (`profiles/gpus/*.toml`)
On first launch, `revry-core` probes GPU vendor, architecture, and live encoder capabilities (NVENC / VA-API caps) to select the matching TOML profile. PCI IDs are used strictly for overrides and quirk tables (such as TU117 Volta NVENC), never as the sole matching mechanism.

```toml
# profiles/gpus/nvidia_turing.toml (RTX 2060 Reference Baseline)
[architecture]
vendor = "nvidia"
generation = "turing"
min_release_year = 2018
# Optional PCI ID overrides/examples (RTX 2060 6GB, RTX 2060 12GB, RTX 2070);
# primary matching uses architecture + live NVENC capability probing.
pci_id_overrides = ["10de:1f08", "10de:1f03", "10de:1f02"]

[recommended]
codec = "hevc"              # AV1 auto-selected on RTX 40xx / RX 7000+
# Note: NVENC Constant QP (NV_ENC_PARAMS_RC_CONSTQP) disables multiPass.
# To enable two_pass = "quarter_res", switch to VBR Constant Quality
# (rate_control = "vbr", target_quality = 22, average_bitrate = 0).
rate_control = "cqp"
cqp_value = 22
nvenc_preset = "p5"
two_pass = "disabled"
spatial_aq = true
temporal_aq = true          # Runs CUDA pre-processing on shaders; validate gaming frame-time impact on RTX 2060
b_frames = 2                # Clamped via NV_ENC_CAPS_NUM_MAX_BFRAMES at runtime (0 on GTX 1650 TU117)
keyframe_interval_sec = 2
max_resolution = "1440p"
fps = 60
buffer_seconds = 60
buffer_storage = "ram"
```

---

## 3. UI / UX Specification (`revry-ui` on `gpui-kit` 0.13)

### 3.1 Stack & Agent Guardrails
- **Dependencies:** Disable default features so upstream `gpui-pre` is not double-compiled alongside `gpui-fast`, while keeping X11 + Wayland support enabled. Explicitly enable `test-support` in `[dev-dependencies]` so `#[gpui_kit::test]` compiles:
  ```toml
  [dependencies]
  gpui-kit = { version = "=0.13.0", default-features = false, features = ["gpui-fast", "component", "assets", "x11"] }

  [dev-dependencies]
  gpui-kit = { version = "=0.13.0", default-features = false, features = ["gpui-fast", "component", "assets", "x11", "test-support"] }
  ```
- **Maturity Note (Document in ADR-002):** `gpui-fast` is officially flagged as experimental; pin exact versions in `Cargo.lock` and validate visual/input regressions via `#[gpui_kit::test]`.
- **Mandatory Worker Rule:** Before writing UI code, Claude subagents MUST consult `longbridge/gpui-kit` v0.13 docs/skills (`/gpui-kit:gpui-kit` and `/gpui-kit:gpui-kit-design-guides`) and write headless UI integration tests using `#[gpui_kit::test]`.
- **Video Preview (Opus 5.5 Ownership):** Render hardware-decoded video frames (FFmpeg/GStreamer) into the Video Stage using `gpui-fast`'s opt-in **Window Composition** feature (supported on Linux Wayland/X11, Windows, and macOS), which embeds a native OS child view (Wayland subsurface / X11 child window / Win32 HWND) while keeping GPUI popovers, menus, and dialogs rendered cleanly above it. Because Window Composition only hosts the native child view and does not provide a video presenter, route the native surface / Vulkan-or-EGL presenter implementation to **Opus 5.5**.

### 3.2 Visual Identity ("Tactile Broadcast Hardware" — Zero AI Slop)
- Flat, high-contrast surfaces with crisp **1px hairline borders** (no purple/cyan gradients, no neon RGB glows, no muddy drop shadows).
- **Accents:** Signal Vermilion (`#FF453A`) for live recording indicators and active trim handles; Emerald (`#22C55E`) for "Recommended" profile buttons/badges.
- **3 Built-in Semantic Themes:**
  1. **OLED Pitch:** `#000000` canvas, `#0B0B0D` panels, `#1E1E22` borders
  2. **Studio Charcoal (Discord-style):** `#18191C` canvas, `#202225` panels, `#2E3136` borders
  3. **Daylight Paper:** `#F5F5F4` canvas, `#FFFFFF` panels, `#E4E4E7` borders
- **Swappable Typography Presets (Settings → Appearance for live A/B evaluation):**
  - Preset A: `Ubuntu` (UI) + `Cascadia Mono` (timestamps, bitrates, FPS, sizes)
  - Preset B: `Inter` / `Geist` (UI) + `JetBrains Mono` (timestamps, bitrates, FPS, sizes)

### 3.3 Tabbed Clip Editor Layout
- **Collapsible Left Sidebar (`Sidebar` + `VirtualList`):** Filter pills (`All`, `Games`, `Desktop`), clip thumbnails, live daemon status footer (`● REC 60s`).
- **Top Center (Video Stage):** Hardware-decoded video preview, minimal transport bar, and top-right action strip (`Save`, `Shrink ▾` popover, `Upload ▾` popover, live estimated file size).
- **Bottom Editor Deck (`Tabs` with smooth spring indicator):**
  - **Tab 1 — Video & Trim:** Full-width video timeline, thumbnail strip, draggable `[` In / Out `]` trim handles, split/cut tools, output format override.
  - **Tab 2 — Audio Mixer:** Stacked per-app audio lanes (`Game`, `Discord/Comms`, `Mic`, `Browser/Other`) with synchronized waveforms, per-track **Mute (`M`)**, **Solo (`S`)**, and volume sliders with live preview.

### 3.4 First-Launch Setup Wizard & 3-Tier Settings
- **First-Launch Wizard (5 Cards):**
  1. Capture Mode & Monitor (Desktop Always-On vs Specific App Allowlist + Monitor picker)
  2. Multi-Track Audio (Split toggle + live list of currently detected PipeWire/WASAPI apps)
  3. GPU Profile & Save Path (Shows detected GPU + one-click **Use Recommended** + directory picker)
  4. Keybind & Save Cue (Default `Alt+F10` customizable `Kbd` recorder + sound cue preview)
  5. Cloud & NAS (Optional / Skip)
- **3-Tier Settings:** Every settings category includes:
  1. Colored **"Recommended"** reset button (loads active GPU TOML defaults).
  2. **Simple Controls** (Duration, Resolution, FPS, Quality, Audio split, Container format, Save cue).
  3. **Advanced Drawer** (Codec, CQP/VBR/CBR, NVENC/VA-API presets, B-frames, GOP, RAM vs Disk buffer, custom PipeWire/WASAPI routing rules).

### 3.5 Zero-Doc Cloud & Home NAS Integration (`revry-cloud`)
- Bundle or auto-manage `rclone` behind a native UI—users never touch CLI flags or docs.
- **OAuth Providers (Google Drive, Dropbox, OneDrive):**
  - "Connect" MUST initiate the remote with `rclone config create revry_<provider> <type> --non-interactive` and drive all subsequent state-machine turns with `rclone config update revry_<provider> --non-interactive --continue --state <state> --result <result>` (or `rclone authorize`) so it never hangs on interactive stdin prompts. Opens the system browser for OAuth consent via localhost callback, saves the remote, and opens an in-app folder picker.
  - **Hard M5 Requirement — Google Drive OAuth Credentials:** Because rclone retired its shared Google Drive `client_id` in 2026, Revry MUST use a verified app-owned OAuth Client ID/Secret and/or allow user-supplied Client ID/Secret in Advanced settings.
- **Home Lab NAS (SFTP / WebDAV / SMB / S3):** 4-field form + "Test Connection" button. When creating SFTP/SMB remotes non-interactively, explicitly obscure passwords via `--obscure` (or `rclone obscure`).

---

## 4. FAQ.md Required Topics

Create `FAQ.md` at repo root covering:
- **Why are there no in-game overlays?** (Anti-cheat risks + Wayland/X11/DE fragmentation; low-latency audio save cue + optional desktop notification works reliably everywhere.)
- **Which Linux distros and desktop environments are supported?** (Built and tested on CachyOS/KDE Plasma, designed DE-agnostically via standard `xdg-desktop-portal` + PipeWire for GNOME, Hyprland, Sway, Cosmic, and X11, with `revry clip` CLI support for compositors without `GlobalShortcuts`.)
- **Which GPUs are supported?** (NVIDIA GTX 16xx / RTX 20xx+ via NVENC; AMD RX 5000+ via VA-API—excluding encoder-less RX 6400/6500 XT; Intel QuickSync via VA-API. Community PRs welcome in `profiles/gpus/`.)
- **Why does Revry save as MKV by default?** (Crash resistance + multi-track Opus; instant auto-remux to MP4 when sharing/exporting.)
- **Privacy & Cloud:** (100% local-first; optional direct uploads only to user-owned Google Drive, Dropbox, OneDrive, or Home NAS via `rclone`.)

---

## 5. Packaging & GitHub Releases

- **Linux (V1):** GitHub Actions release workflow building on an older LTS runner (for broad `glibc` compatibility), dynamically linking system GPU/PipeWire libs:
  - Universal **AppImage** + **`.deb`** via `cargo-packager`
  - **`.rpm`** via `cargo-generate-rpm` (or `nfpm`)
  - **AUR `PKGBUILD`** (`revry-bin` / `revry-git`) for Arch / CachyOS
  - **Flatpak** manifest (Flathub-ready, native portal permissions)
- **Windows (V2):**
  - Dedicated **`Revry-Setup-x64.exe`** installer (Inno Setup or NSIS) registering optional daemon startup task, Start Menu shortcuts, and clean uninstaller
  - Automated **Winget** manifest PR per release tag

---

## 6. Phased Execution Roadmap (For Antigravity Orchestrator)

Execute milestones sequentially. Before starting each milestone, Antigravity writes a brief task plan and assigns subtasks to Claude CLI workers (`Opus 5.5` / `Sonnet 5.5` / `Haiku 5.5`).

- **M0 — Autonomous Repo Bootstrap & SDE/STE Scaffolding:**
  - `git init`, `.gitignore` (ignoring `/local/`), `rust-toolchain.toml` (`>= 1.92.0`), `local/` dir, Cargo workspace (`crates/revry-*`, including `revry-cli`), GitHub Actions CI (`fmt`, `clippy`, `test`), `README.md`, `FAQ.md`, `CONTRIBUTING.md`, `docs/adr/001-003`, `profiles/gpus/` schema + Volta TU117 / Turing / Ampere / Ada / RDNA1 / RDNA2 / RDNA3 / RDNA4 / QSV TOML profiles.
  - Create and push public repo automatically via `gh repo create revry --public --source=. --remote=origin --push`.
- **M1 — Linux Capture & Hardware Encode Engine (`revry-capture`, `revry-encode`):**
  - Wayland portal (`ashpd`) + PipeWire DMA-BUF capture with mandatory `MemFd`/`MemPtr` SHM fallback and format/modifier diagnostics, X11 fallback, NVENC (with runtime `NV_ENC_CAPS_NUM_MAX_BFRAMES` clamping) & VA-API HEVC/AV1 encoder (with VA-API config attribute probing), RAM circular buffer, CLI smoke test dumping a 60s MKV on signal.
- **M2 — Multi-Track PipeWire Audio & Remuxer (`revry-audio`, `revry-encode`):**
  - Per-app PipeWire node capture into multi-track MKV Opus + `<1s` stream-copy trimmer/track-muter + GPU 2-pass "Shrink" compressor + `ffprobe` integration tests (including VCN4 1080p AV1 container-crop verification).
- **M3 — Headless Daemon, CLI, Hotkeys & Save Cue (`revry-daemon`, `revry-cli`):**
  - `tray-icon` (`ksni` D-Bus backend scoped to Linux), global hotkeys (Wayland `GlobalShortcuts` with `ashpd/global_shortcuts` + X11 + `revry-cli` `revry clip` IPC trigger + optional `evdev`), `rodio` save chime, local IPC server, Desktop vs Allowlist capture modes, 2-hour soak test on RTX 2060.
- **M4 — `gpui-kit` 0.13 GUI & Tabbed Editor (`revry-ui`):**
  - `gpui-fast` (`default-features = false`), 3 themes, swappable font presets, First-Launch Wizard, 3-Tier Settings, Tabbed Video/Audio editor, Window Composition native video presenter (**Opus 5.5**), `#[gpui_kit::test]` suite (`test-support` dev-dependency).
- **M5 — Zero-Doc Cloud/NAS & Linux Releases (`revry-cloud`, `packaging/linux`):**
  - Non-interactive managed `rclone` OAuth (`create` → `update --continue`) + obscured NAS passwords + verified/user-supplied Google Drive OAuth credentials + GitHub Actions release pipeline (AppImage/`.deb` via `cargo-packager`, `.rpm` via `cargo-generate-rpm`, Flatpak, AUR).
- **M6 — Windows V2 Port (`revry-capture`, `revry-audio`, `revry-encode`, `packaging/windows`):**
  - WGC capture, WASAPI Process Loopback, NVENC/AMF/QSV Windows backend, Win32 message loop for `tray-icon`, dedicated `Revry-Setup-x64.exe` installer + Winget manifest.