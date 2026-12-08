# FAQ

## Why are there no in-game overlays?

Overlays can trigger anti-cheat systems. Wayland, X11 and each desktop handle overlays in different ways. Revry plays a short low-latency audio chime and can show a desktop notification. Both work everywhere.

## Which Linux distros and desktop environments are supported?

Revry is built and tested on CachyOS with KDE Plasma. It uses standard `xdg-desktop-portal` and PipeWire. This design also targets GNOME, Hyprland, Sway, Cosmic and X11. Some compositors have no `GlobalShortcuts` portal. On these, bind `revry clip` in the compositor config.

## Which GPUs are supported?

- NVIDIA GTX 16xx and RTX 20xx and newer, through NVENC.
- AMD RX 5000 and newer, through VA-API. The RX 6400 and RX 6500 XT have no hardware encoder.
- Intel QuickSync, through VA-API.

Per-GPU defaults live in `profiles/gpus/`. Pull requests are welcome. See `CONTRIBUTING.md`.

## Why does Revry save as MKV by default?

MKV survives a crash during a buffer flush. It also holds many Opus audio tracks. Revry remuxes to MP4 without re-encoding when you share or export a clip.

## Privacy and cloud

Revry is local-first. It sends no data to Revry servers. Optional uploads go only to your own Google Drive, Dropbox, OneDrive or home NAS, through `rclone`.
