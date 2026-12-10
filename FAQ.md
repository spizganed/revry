# FAQ

## Why are there no in-game overlays?

Overlays can trigger anti-cheat systems. Wayland, X11 and each desktop handle overlays in different ways. Revry plays a short low-latency audio chime and can show a desktop notification. Both work everywhere.

## Which Linux distros and desktop environments are supported?

Revry is developed on CachyOS with KDE Plasma. It uses standard `xdg-desktop-portal` and PipeWire, and it has an X11 capture path. Other desktops (GNOME, Hyprland, Sway) need less testing, so please report problems. Revry needs FFmpeg 8 (`libavcodec` 62): Ubuntu 26.04, Fedora 43, Arch and CachyOS ship it. On an older distribution, use the Flatpak. Some compositors have no `GlobalShortcuts` portal. On these, bind `revry clip` in the compositor config.

## Which GPUs are supported?

- NVIDIA GTX 16xx and RTX 20xx and newer, through NVENC.
- AMD RX 5000 and newer, through VA-API. The RX 6400 and RX 6500 XT have no hardware encoder.
- Intel QuickSync, through VA-API. The VA-API path has had less hardware testing than NVENC.

Per-GPU defaults live in `profiles/gpus/`. Pull requests are welcome. See `CONTRIBUTING.md`.

## Why does Revry save as MKV by default?

MKV survives a crash during a buffer flush. It also holds many Opus audio tracks. Trim and track mute use stream copy, so they do not re-encode. Use Shrink to make a small MP4 or MKV file for sharing.

## Privacy and cloud

Revry is local-first. It sends no data to Revry servers. Optional uploads go only to your own Google Drive, Dropbox, OneDrive or home NAS, through `rclone`. Revry keeps its own `rclone` config file and never reads your global one.
