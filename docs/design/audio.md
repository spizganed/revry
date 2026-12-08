# Audio (Linux)

Code: `crates/revry-audio` and `crates/revry-encode/src/audio.rs`. Status: M2. The unit tests and the encode integration test pass. No test with a real PipeWire daemon yet.

## Tracks

Revry writes up to four Opus tracks after the video track:

| Stream | Track | Title | Content |
| --- | --- | --- | --- |
| 1 | `Game` | Game | The focused game or app, and the apps in the `game` list. |
| 2 | `Comms` | Comms | Voice chat: Discord, Vesktop, TeamSpeak, Mumble. |
| 3 | `Mic` | Mic | The default source. |
| 4 | `Background` | Background | Browsers, music players, notifications, and all other apps. |

Each audio track has the language `und`.

When the user sets `split = false`, Revry writes two tracks: `Game` (all apps) and `Mic`. The microphone stays separate, because the user often mutes only the microphone before a share.

## Routing rules

`RoutingRules` is a serde type with defaults (`AudioConfig.routing`). It has `split`, `game`, `comms` and `background`. Each list holds patterns. A pattern matches an app when the lowercase `application.process.binary` or `application.name` is equal to the pattern, or starts with the pattern and then a character that is not a letter or a digit. Thus `firefox` matches `firefox-bin`.

`classify(node, rules, focused_app)` is a pure function. It returns the track of a node, or `None` when Revry does not capture the node:

1. A source goes to `Mic` only if it is the default source. Revry ignores other sources.
2. With `split = false`, every app stream goes to `Game`.
3. An app in the `game` list goes to `Game`.
4. An app in the `comms` list goes to `Comms`.
5. An app in the `background` list goes to `Background`.
6. The focused app goes to `Game`.
7. All other app streams go to `Background`.

The lists win over focus. Thus a focused browser stays in `Background`. To record a browser game in `Game`, add the browser to `game`.

`AudioConfig.bitrate_kbps` sets the Opus bitrate of each track. The default is 128.

## Registry watcher

`AudioCapture::start` starts one thread with a PipeWire main loop. The thread:

1. Watches the registry. It binds each node with `media.class` `Stream/Output/Audio`, `Audio/Source` or `Audio/Source/Virtual`, and reads the full properties from the node info event. The global properties do not have `application.process.binary`.
2. Binds the metadata object with `metadata.name = default`. The key `default.audio.source` gives the default source as JSON (`{"name": "..."}`).
3. Keeps the nodes in `Graph` (plain data, with unit tests). After each change, `Graph::plan` gives the nodes to capture. The thread opens and closes streams to match the plan.

`set_focus` and `set_rules` send a command to the thread. The thread then plans again. `nodes()` returns the current audio nodes.

## Capture streams

Revry opens one input stream for each routed node. The stream properties are:

- `target.object` = the node `object.serial`. PipeWire never reuses a serial. The node id can come back for a different node.
- `stream.capture.sink = false`. The target is an app stream or a source, not the monitor of a sink.
- `node.dont-reconnect`, `node.dont-fallback` and `node.dont-move` = `true`. When the app stream goes away, the session manager must not link the Revry stream to the microphone or to another node.

The stream asks for F32LE, 48 kHz, stereo (FL, FR). PipeWire converts the node output to this format. The capture taps the app stream before the sink, so other apps and the sink filters do not get into the track. The app volume in the mixer applies, because PipeWire applies it inside the app stream node.

Each buffer goes to the caller as an `AudioChunk` (node id, track, pts, samples) over a bounded channel. When the channel is full, the stream drops the chunk and logs a warning. The PipeWire thread never blocks.

## Clock

All pts values use `CLOCK_MONOTONIC` in nanoseconds (`revry_audio::monotonic_ns`). The video path uses the same clock: the PipeWire buffer header and `revry_capture::monotonic_ns`. Audio and video pts thus compare without a conversion. `CLOCK_MONOTONIC` does not jump when the wall clock changes.

The pts of a chunk is the time of the process callback minus the buffer length. This value has some jitter. The mixer removes the jitter (see below).

## Mixer

`Mixer` is pure and has unit tests. Block `k` of each track starts at `origin_ns + k * 20 ms` and holds 960 stereo frames. The size is one Opus frame.

- `push` adds the samples of a source to its track at the frame position of its pts.
- A source stays continuous: its next chunk starts where the last chunk ended. If the pts moves more than one block from that position, the source starts again at the new pts.
- `pop_ready(now)` emits each block that ends at least `latency` before `now`. It clamps the sum to `[-1, 1]`.
- A track without sources gives silence. Thus every track has a block for each 20 ms and stays in sync with video.
- A source that joins late lands at its pts. Samples for blocks that are already out are dropped.

## Encode and save

`AudioEncoder` opens `libopus` at 48 kHz stereo, with a 20 ms frame and the bitrate from the config (`DEFAULT_AUDIO_BITRATE` is 128 kbit/s). It takes one mixer block and returns `EncodedPacket` values with the stream index of the track. Packet times are microseconds, the same as video.

`ReplayBuffer` keeps the video and the audio packets in one ring. Eviction drops whole GOPs of the video stream. A video encoder has delay, so the audio of a time arrives before the video keyframe of that time. Eviction thus keeps the packets of other streams with a pts at or after the new keyframe.

`save` writes the snapshot by stream copy. The first video keyframe sets the start. `save` drops audio packets that start before it, so all tracks start within one Opus frame of the video. Each stream gets its `StreamParams.title`, and audio streams get the language `und`. `mute_tracks` and `trim` keep the title and the language of each kept stream.

## Test without PipeWire

`crates/revry-encode/tests/audio.rs` encodes 10 s of libx264 video and four sine tracks into a 5 s buffer, saves an MKV and runs `ffprobe`. It checks 1 H.264 and 4 Opus streams, the titles, the duration, and that each audio track starts within 50 ms of the video. Then `mute_tracks` removes stream 2 (`Comms`), and `ffprobe` shows 3 Opus streams.

## Open items

- Test the capture streams with a real PipeWire and WirePlumber on the PC: one app per track, an app that closes, a change of the default source.
- The daemon must connect `AudioCapture`, `Mixer`, `AudioEncoder` and `ReplayBuffer`, and set the focused app.
- An app with many output streams gets one capture stream for each.
