# UI design (`revry-ui`)

Status: M4 phase 3 (shell, library, player, editor deck, Save, Shrink, polish). Upload, the wizard and settings come in later phases.

## Principle

Revry is a replay deck, not a video editor. Each screen has one job, and its main action is the most visible item:

- Library: find the moment. Compact rows (thumbnail, title, one mono detail line), newest first.
- Stage: watch it, cut it and save it in seconds. Save is the main action of the stage.

The bold part is the deck only: the vermilion In and Out handles, the vermilion playhead, the mono timecode readout and the hairline ticks of the scrub bar. The playhead is a Signal Vermilion line (`signal` fill) on the scrub bar and on the thumbnail strip, so the two agree. It stays a thin line and has no grip, so it does not look like a handle. Everything else is quiet: flat panels, 1 px borders, no gradients, no glows, no shadows. A primary button is the text colour on the canvas, not vermilion, because vermilion means "live" and "the playhead".

## Layout

```
+-------------+----------------------------------------------------------+
| R Revry ⚙ ⇤ | clip title  0:30 75.4 MB   ≈ 24.1 MB [Save] [Shrink ▾]  |
|-------------|----------------------------------------------------------|
| All clips 6 |                                                          |
| [thumb] ... |                     video stage                          |
| [thumb] ... |                                                          |
|             |----------------------------------------------------------|
|             | ▶ 00:12.34 / 00:30.00 |--|----|----|----|----|----|----| |
|             |----------------------------------------------------------|
|             | Video & Trim  Audio    In 00:02.00 Out 00:12.00 Length 0:10 [MKV|MP4] |
|             | ‾‾‾‾‾‾‾‾‾‾‾‾                                             |
|             |  0:00     0:05     0:10     0:15     0:20     0:25       |
| ● REC 60s   | ▌[]][][][][][][][][][][][][][][][][][][][][][][][][]▐     |
+-------------+----------------------------------------------------------+
```

- Sidebar (`ui/app.rs`): header (brand, Appearance menu, collapse), the library list, the status footer. Collapsed, it is a rail with the brand, the expand button and the status mark (tooltip) with its action.
- Stage (`ui/stage.rs`): title bar with the action strip at its right end, picture, transport (play or pause, timecode, scrub bar), editor deck.
- Action strip (`ui/stage/jobs.rs`): the live size estimate (mono, muted), Save (primary) and Shrink (outline, popover). While a job runs for more than 300 ms, the strip shows its progress and Cancel instead.
- Editor deck (`ui/stage/deck.rs`): a tab row and a body of fixed height, so a tab change does not move the picture. The tabs have one width (`TAB_W`). A 2 px underline in the text colour marks the selected tab and slides to the new tab (Slide).
  - Video & Trim: one trim readout (In, Out and Length, mono values, even `space::MD` gaps), the format switch, a time ruler and the thumbnail strip with the In and Out handles and the playhead line. The format switch is a segmented control: a hairline track on the canvas, two segments of one width (`SEGMENT_W`) and a thumb in the `selected` colour with a `tick` border that slides to the selected format (Slide). Outside the range the strip is dimmed (`DIM_OUTSIDE`); 2 px vermilion edges mark the range. In hangs to the left of its mark and Out to the right, so neither covers the range.
  - Audio: one lane for each audio track: a mute icon button (speaker `volume-2`, muted `volume-x`; the tooltip and the screen reader label name the track), track title, volume slider (0 to 200 %), readout. The icon fades in when it changes (Reveal). The body holds 4 lanes without a scroll (`DECK_BODY`, `LANE`). A note says that the change applies to the saved file and the preview has no sound.
- Message (snackbar): at the bottom of the picture, so it never covers the deck, at most `SNACK_W` wide. A result hides after `SNACK_HIDE`; an error stays until closed.

## Tokens

`crates/revry-ui/src/tokens.rs` is the only place with colours, sizes, type sizes and durations. Screens read the `Look` global. `Look::apply` also writes the palette into the gpui-kit `Theme`, so kit components (buttons, menus, tooltips) match.

| Role | OLED Pitch | Studio Charcoal (default) | Daylight Paper |
|---|---|---|---|
| canvas | #000000 | #18191C | #F5F5F4 |
| panel | #0B0B0D | #202225 | #FFFFFF |
| border | #1E1E22 | #2E3136 | #E4E4E7 |
| text | #F4F4F5 | #F2F3F5 | #18181B |
| text_muted | #9D9DA6 | #A8ABB2 | #5B5B63 |
| signal (fill) | #FF453A | #FF453A | #FF453A |
| signal_text | #FF453A | #FF7A70 | #C4291F |

Signal Vermilion #FF453A on white is 3.0:1, below 4.5:1 for text. So vermilion text uses `signal_text`, a lighter or darker tone per theme. The fill (dot, playhead) stays #FF453A. Emerald #22C55E is kept for "Recommended" fills only. The unit test `text_contrast_is_at_least_4_5_in_every_theme` checks text, muted, signal and error text on canvas, panel, hover and selected surfaces in all 3 themes.

Type presets: A = Ubuntu + Cascadia Mono (default), B = Inter + JetBrains Mono. Mono is used for every number: timecodes, durations, sizes, dates, the clip count, "REC 60s". The fonts are in the binary (`crates/revry-ui/assets/fonts`, OFL and Ubuntu Font License texts next to them).

Icons come from the gpui-kit Lucide set. The kit does not bundle `volume-2` and `volume-x` by default, so the binary carries them (`assets/icons`, the Lucide ISC licence text next to them). `src/assets.rs` serves them under `revry/icons/` and gives every other path to the gpui-kit `Assets`.

Spacing follows the gpui-kit scale (2, 4, 8, 12, 16, 24, 32 px at a 16 px rem). Sizes are in rem, so a larger base font scales the whole UI. The hairline is 1 physical px on purpose.

Motion roles (`tokens::Motion`): Press 90 ms, Panel 180 ms (sidebar width, ease-out cubic), Reveal 140 ms, Pulse 1600 ms, Slide 220 ms (a spring with damping 0.8: the tab underline and the format thumb; a second change during a slide turns the mark from where it is). With reduced motion (`cx.reduce_motion()`, from the desktop portal) the movement roles are 0 ms. The deck body (on a tab change), the strip frames (when they load), the audio lanes, the mute icon, the action strip (idle or busy) and the message fade in with Reveal. The Slide spring settles at once with reduced motion. Hover and pressed colours of gpui-kit buttons change at once: the kit has no transition for them. A fade does not move content, so it stays with reduced motion. The gpui-kit popover has its own 150 ms open motion.

## States

| Place | States |
|---|---|
| Library | loading (spinner), empty (where clips go and the folder path), folder missing (same as empty: the daemon makes it on the first save), read error (what failed, what to do), list |
| Row | default, hover, selected, selected with keyboard focus (2 px focus ring), thumbnail loading (flat slot), thumbnail failed (warning icon), long title (ellipsis) |
| Stage | no clips (how to save the first clip, with the configured hotkey), no clip open (pick one, keys), opening (spinner after 300 ms), playing, paused, ended, looping inside the trim range, failed (FFmpeg message and the next step) |
| Strip | frames loading (flat slots), frame failed (empty slot), ready, handle drag (the picture follows the handle) |
| Deck tabs | default (muted text), hover (hover fill, text colour), pressed, selected (text colour and the underline), focus-visible (focus ring) |
| Format switch | default, hover, pressed, selected (thumb), focus-visible (focus ring), disabled while a job runs or the clip opens (kit disabled text; the thumb stays) |
| Mute button | playing (`volume-2`), muted (`volume-x` on the selected fill), hover, pressed, focus-visible, disabled while a job runs |
| Audio tab | loading (spinner), read error (Save copies the tracks unchanged), no audio tracks, lanes; a muted lane has muted text, a disabled slider and the readout "Muted" |
| Save | disabled with the reason in the tooltip (still opening, cannot read the clip, a job runs, In equals Out, nothing changed), ready, saving (progress bar and percent after 300 ms, Cancel), cancelled (message: no file was written), failed (message: what failed and what to do; the original is unchanged), done (message with the new name; the new clip appears in the library and gets selected) |
| Shrink | disabled with the reason (still opening, the daemon does not run, a job runs), popover open (10, 25, 50 MB, custom MB; a note when a trim is set: Shrink uses the whole clip), custom size error (the valid range), shrinking (spinner, target, Cancel), cancelled, failed (the daemon error or no answer, with the next step), done (like Save) |
| Footer | connecting, REC Ns (vermilion dot and mono text), waiting for capture, paused (Resume), capture stopped after a portal cancel (Resume), daemon not running (Start), starting (spinner), start failed (the command to run in a terminal) |
| Config | a bad `config.toml` shows a note: the UI uses the defaults |

Only one job (Save or Shrink) runs at a time. A job keeps running when the user opens another clip. Its result selects the new clip only if the stage still shows the source clip.

## Keyboard

Space or K: play or pause. Left or J, Right or L: seek 5 s. I and O: set In and Out at the playhead (an In after Out moves Out to the end; an Out before In moves In to 0). Ctrl+S: Save. Ctrl+Shift+S: open the Shrink popover. Esc: cancel the running job, else close the popover or the message. F: switch the output format. Ctrl+1 and Ctrl+2: the deck tabs. Alt+1 to Alt+4: mute or unmute audio track 1 to 4. Up and Down: select and open the clip above or below. Ctrl+B: collapse or expand the sidebar. Ctrl+Q: quit.

Keys without a modifier use the context `RevryApp && !Input`, so they type text in the custom size field. Tab moves between the list and the buttons (gpui-kit Root). Every button has a tooltip with its name and key; a disabled button adds the reason.

## Data

- Clip folder: `save_dir` from `config.toml` (`Config::resolved_save_dir`, default `~/Videos/Revry`). The UI polls the folder time each second and scans again when it changes.
- Titles: `Revry_YYYY-MM-DD_HH-MM-SS.mkv` shows as "Replay HH:MM:SS"; `_N` adds "(N)"; `_<N>mb` (Shrink) adds ", shrunk to N MB". Other names stay as they are.
- Filters: the spec asks for All, Games and Desktop. Nothing marks a clip as a game: the daemon writes the same name in every capture mode and no metadata. So v1 shows only "All clips". A filter needs the daemon to write the capture mode or the allowlist app into the file name or the MKV tags first.
- Thumbnails: two tasks run FFmpeg on the GPUI background executor. They open each clip with FFmpeg, seek to 10 % (at most 2 s), scale to 160x90 and write a PNG to `$XDG_CACHE_HOME/revry/thumbs/<hash>.png`. The hash covers the path, the size and the time, so a changed file gets a new thumbnail. GPUI loads the PNG off the UI thread.
- Daemon: `Status` over IPC each second. Start runs `revry-daemon` (next to `revry-ui`, else from `PATH`) in its own process group. If the socket does not answer within 6 s, the footer says to run it in a terminal.
- `ui.toml` (next to `config.toml`) keeps the theme, the type preset and the sidebar state. The daemon does not read it.
- Editor facts: a task for each opened clip reads the audio tracks (title, bitrate), the keyframe times (the container index, else a packet scan) and 24 strip frames (keyframes only, 160x90 PNG in `<thumbs>/strip/<key>_<n>.png`, with the key of the thumbnail). A new clip stops the task. All FFmpeg work except the player decoder runs on the GPUI background executor, so results come back to the UI thread without a wake from another thread (the GPUI test scheduler rejects such a wake).
- Trim: In snaps back to the keyframe at or before it, because Save copies the streams without a re-encode. Out stays where it is set.
- Size estimate: the mean bitrate of the file times the output length, less the bitrate of muted tracks (128 kbit/s when the file does not say).
- Save: `revry_encode::export` on the background executor: stream copy of the range, a muted track left out, another gain re-encoded to Opus. It writes `<stem>_edit.<ext>` next to the clip (then `_edit_2` and up), never over a file, through a `.part` file that it renames at the end. The format override sets the extension.
- Shrink: `Request::Shrink { input, target_mb }` over the daemon socket, without a read timeout. The daemon writes `<stem>_<N>mb.mp4` next to the clip and answers `Shrunk(path)` or `Error(text)`. Cancel closes the socket; the daemon then stops the job and removes the output.

## Player v1 and the presenter decision

Decided: decode with FFmpeg (`media::Decoder`, one thread) and give GPUI one `RenderImage` for each frame. No audio (muted by design). The decoder runs up to 6 frames ahead. On each display frame the stage shows the newest frame whose time has come; a frame replaced before it was drawn counts as dropped. Old images leave the GPU atlas two frames after they left the screen.

- Decode: the GPU first (NVDEC through CUDA, then VA-API), with a copy of each frame to memory (`av_hwframe_transfer_data`). If no GPU decoder opens, or one fails before its first frame, the CPU decodes with FFmpeg frame threads. `REVRY_HWDEC=cuda|vaapi|none` picks one.
- Scale: swscale scales each frame to the picture size on screen (physical pixels, at most 3840x2160, never up) and converts it to BGRA. The stage measures the picture area each frame and sends a new size to the decoder when it changes by more than 16 px.

Bench (2026-12-09, PC: CachyOS, RTX 2060, release build, `revry-ui --open <clip> --bench 20`, private headless sway at 1920x1080 with the GPU). Clip: 1920x1080, 60 fps, HEVC (hevc_nvenc, 20 Mbit/s), 2 Opus tracks, 30 s. The picture area with the deck is 1396x786. CPU is the whole UI process (all threads), from `getrusage`, 100 % = one core.

| Decoder | Picture | Presented in 20 s | Dropped | UI process CPU |
|---|---|---|---|---|
| NVDEC (default) | 1396x786 | 1187 and 1196 | 13 and 4 | 25.7 % and 24.5 % |
| VA-API (`REVRY_HWDEC=vaapi`) | 1396x786 | 1189 | 11 | 28.0 % |
| CPU (`REVRY_HWDEC=none`) | 1396x786 | 1188 | 12 | 55.4 % |
| CPU, phase 1 (no scale to the stage) | 1920x1080 | 1183 | 17 | 78.9 % |

So the goal (under 30 % of one core for 1080p60 HEVC) holds with NVDEC and with VA-API. The rest of the cost is the copy from GPU memory, swscale and the GPUI upload.

GPUI caps an inactive window at about 30 fps (`WindowOptions::inactive_frame_interval`), and a headless sway window is never active. The main window sets it to `None`. This costs nothing when idle, because the stage asks for frames only while a clip plays or loads.

Decision: keep this path for v1. The native Window Composition presenter is not needed now. An X11 session on a GPU is not measured yet; Xvfb (software rendering) is only for screenshots.

## Tests

`cargo test -p revry-ui`: unit tests (tokens and contrast, titles and formats, folder scan, thumbnail cache key, footer states, IPC poll against a fake socket, prefs file, tick steps, picture fit, the Shrink IPC call against a fake socket, and the editor rules in `edit.rs`: trim, marks, handle pick, keyframe snap, estimate, Save rules, export options, output names, error text, custom Shrink size) and UI integration tests in `tests/ui.rs` with `#[gpui_kit::test]` (empty library, arrow-key selection, sidebar collapse, footer states, theme action, trim keys with Save to a new clip, Audio tab and format override, Shrink disabled reason, popover and error). The editor tests make a real 320x180 MPEG-4 clip with FFmpeg.

Screenshots: `local/shots/m4-p1-*.png`, `m4-p2-*.png` and `m4-p3-*.png` (not in git). They come from a private headless sway (`grim`) and Xvfb, never the user's desktop.
