# FAQ

## Why are there no in-game overlays?

Overlays can trigger anti-cheat systems. Wayland, X11 and each desktop handle overlays in different ways. Revry plays a short low-latency audio chime and can show a desktop notification. Both work everywhere.

## Which Linux distros and desktop environments are supported?

Revry is developed on CachyOS with KDE Plasma. It uses standard `xdg-desktop-portal` and PipeWire, and it has an X11 capture path. Other desktops (GNOME, Hyprland, Sway) need less testing, so please report problems. Revry needs FFmpeg 8 (`libavcodec` 62): Ubuntu 26.04, Fedora 43, Arch and CachyOS ship it. On an older distribution, use the Flatpak. Some compositors have no `GlobalShortcuts` portal. See the next section.

## How do I set the save key on my desktop?

- KDE Plasma: the `GlobalShortcuts` portal binds `Alt+F10`. Change it in the system shortcut settings.
- GNOME: the portal binds the key. It needs `gnome-control-center`. Without it, bind `revry clip` in Settings > Keyboard. GNOME uses `Alt+F10` for "Toggle maximization" by default and takes the key first. Pick another key in Revry, or remove that shortcut in Settings > Keyboard > Keyboard Shortcuts > Windows.
- Hyprland: add `bind = ALT, F10, global, dev.revry.Revry:save-clip` to `hyprland.conf`.
- sway: add `bindsym Alt+F10 exec revry clip` to the sway config. sway has no `GlobalShortcuts` portal.
- X11: Revry grabs the key itself.
- Other desktops: bind `revry clip` in the desktop shortcut settings. Or set `evdev = true` under `[hotkey]` and join the `input` group. Revry then reads the key from `/dev/input/event*`.

When no key is bound, `revry-ui` shows "Save key not bound" and the bind line for your desktop. `revry doctor` shows the `GlobalShortcuts` state.

## Which GPUs are supported?

- NVIDIA GTX 16xx and RTX 20xx and newer, through NVENC.
- AMD RX 5000 and newer, through VA-API. The RX 6400 and RX 6500 XT have no hardware encoder.
- Intel QuickSync, through VA-API. The VA-API path has had less hardware testing than NVENC.

Per-GPU defaults live in `profiles/gpus/`. Pull requests are welcome. See `CONTRIBUTING.md`.

## Why does Revry save as MKV by default?

MKV survives a crash during a buffer flush. It also holds many Opus audio tracks. Trim and track mute use stream copy, so they do not re-encode. Use Shrink to make a small MP4 or MKV file for sharing.

## Privacy and cloud

Revry is local-first. It sends no data to Revry servers. Optional uploads go only to your own Google Drive, Dropbox, OneDrive or home NAS, through `rclone`. Revry keeps its own `rclone` config file and never reads your global one.
