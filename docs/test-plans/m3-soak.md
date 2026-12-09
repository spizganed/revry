# M3 soak test: 2 hours on RTX 2060

Milestone: M3 (headless daemon). This plan checks that the daemon buffers and saves clips for 2 hours with no leak, no crash and no bad clip.

## Setup

- Machine: reference PC with an RTX 2060 (NVENC, Turing profile). One monitor, 1080p or 1440p.
- Session: Wayland or X11 with the portal or X11 capture working. Test one session type for each run. Run both over time.
- Packages: `ffmpeg` (for `ffprobe`), `procps` (`ps`), `sysstat` (`pidstat`).
- Build: `cargo build --release -p revry-daemon -p revry-cli`.
- Config in `$XDG_CONFIG_HOME/revry/config.toml`:

```toml
save_dir = "/tmp/revry-soak/clips"
container = "mkv"
audio_split = true
save_cue = false
notify = false

[capture]
mode = "desktop"
monitor = "1"
```

- Workload: play a game, or a looping 60 fps video in full screen, with sound from 2 apps. Do not let the screen lock or sleep.
- Disable the sleep timer: `systemd-inhibit --what=idle:sleep sleep 8000 &`.

## Start

```sh
mkdir -p /tmp/revry-soak/clips
cd /root/projects/revry
nohup target/release/revry-daemon > /tmp/revry-soak/daemon.log 2>&1 &
PID=$(pgrep -x revry-daemon)
echo "$PID" > /tmp/revry-soak/pid
target/release/revry status
```

Expected: `buffering: true`, `paused: false`, `drops: 0`.

## Sampler

Run in a second terminal. It writes one line every 60 s for 2 h (120 samples).

```sh
PID=$(cat /tmp/revry-soak/pid)
echo "t_s rss_kb anon_kb fds threads cpu_pct drops buffer_s" > /tmp/revry-soak/samples.txt
for i in $(seq 0 120); do
  rss=$(awk '/VmRSS/{print $2}' /proc/$PID/status)
  anon=$(awk '/RssAnon/{print $2}' /proc/$PID/status)
  fds=$(ls /proc/$PID/fd | wc -l)
  thr=$(awk '/Threads/{print $2}' /proc/$PID/status)
  cpu=$(ps -o %cpu= -p $PID)
  st=$(/root/projects/revry/target/release/revry status)
  drops=$(echo "$st" | awk '/drops/{print $2}')
  buf=$(echo "$st" | awk '/buffer_seconds/{print $2}')
  echo "$((i*60)) $rss $anon $fds $thr $cpu $drops $buf" >> /tmp/revry-soak/samples.txt
  sleep 60
done
```

`VmRSS` includes the mappings of the GPU driver (`/dev/nvidiactl` and the NVIDIA libraries, about 140 MB with NVENC). The driver maps them when the encoder opens and unmaps them when it closes, so `VmRSS` changes at a pause and a resume. `RssAnon` is the memory of the daemon itself (heap and replay buffer). The RSS limit uses `RssAnon`.

`%cpu` from `ps` is the mean since start. For the CPU limit, also record a 60 s window each 10 min:

```sh
pidstat -p $PID 60 1 | awk '/Average/{print $8}'
```

## Actions during the run

| Time (min) | Action |
| --- | --- |
| 0, 10, 20, ... 110 | `revry clip` (12 clips). Wait 5 s. |
| 30 | `revry pause`, wait 60 s, `revry resume`. Check `buffering` returns to true. |
| 45 | Press the save hotkey (default `Alt+F10`) twice, 3 s apart. |
| 60 | `revry shrink <newest clip> --target 10`. Check the output size. |
| 90 | Change the game or the full-screen app. Check capture continues. |

Save the clip path that `revry clip` prints. Do not delete clips during the run.

## Checks after the run

Clip validity, for each clip:

```sh
for f in /tmp/revry-soak/clips/*.mkv; do
  ffprobe -v error -show_entries format=duration:stream=codec_name,codec_type,width,height \
    -of compact "$f" > /tmp/revry-soak/probe.txt || echo "BAD $f"
  ffmpeg -v error -i "$f" -map 0:v -f null - 2>> /tmp/revry-soak/decode.txt || echo "DECODE FAIL $f"
  ffprobe -v error -select_streams v:0 -count_packets \
    -show_entries stream=r_frame_rate,avg_frame_rate,nb_read_packets:format=duration \
    -of compact "$f" >> /tmp/revry-soak/rate.txt
done
wc -c /tmp/revry-soak/decode.txt
```

The video has a constant frame rate at the profile `fps` (60 on the RTX 2060), whatever the monitor refresh rate. Expected in `rate.txt`: `r_frame_rate=60/1` and `avg_frame_rate=60/1`, and `nb_read_packets` is 60 times the duration, plus or minus 5. The decode with `-map 0:v` prints nothing: a "non monotonically increasing dts" line means frames closer than 1/60 s.

Also check, for each clip: first frame is a keyframe, the video duration is within 2 s of `buffer_seconds`, the audio tracks count equals the expected tracks, audio and video start within 100 ms of each other:

```sh
ffprobe -v error -select_streams v:0 -show_entries packet=flags -read_intervals %+#1 -of csv=p=0 "$f"
ffprobe -v error -show_entries stream=index,codec_type,start_time -of csv "$f"
```

Log scan:

```sh
grep -ciE "panic|error|warn" /tmp/revry-soak/daemon.log
```

Process end: `revry-daemon` must still run, and `kill -TERM $PID` must end it in 5 s with no clip file left half written (`ls -A /tmp/revry-soak/clips | grep part` prints nothing).

## Pass criteria

All of these must hold.

| Metric | Limit |
| --- | --- |
| Daemon alive at 2 h, no restart, no panic in the log | yes |
| RSS (`RssAnon`, driver mappings not counted) | below 150 MB plus the replay buffer; the slope from min 10 to min 120 is below 2 MB per hour; after the pause and resume at min 30 it returns to its level before the pause, plus or minus 10 MB, once the buffer is full again |
| File descriptors | no growth: last sample is at most the first sample plus 5 |
| Threads | no growth: last sample equals the first sample, plus or minus 2 |
| CPU, 60 s windows | below 3 % on each window; the mean of all windows below 3 % |
| `drops` | 0 from min 0 to min 120 at 60 fps; if not 0, the rate stays below 0.1 % of the frames and does not grow with time |
| `buffer_seconds` | reaches the configured length and stays there (after the fill time) |
| Clips | 12 of 12 from `revry clip`, plus the 2 hotkey clips, all valid: `ffprobe` exit 0, video decode (`-map 0:v -f null -`) with no output, first frame is a keyframe |
| Frame rate | each clip: `r_frame_rate` and `avg_frame_rate` are `60/1`, packets are 60 per second of duration, plus or minus 5 |
| Clip duration | within 2 s of the buffer length |
| Audio | expected track count in each clip; no track missing after the pause at min 30 |
| Pause and resume | `buffering` is true again in 5 s; the first clip after it is valid |
| Shrink | the output is at most 10 MB, and `ffprobe` passes |
| Save latency | `revry clip` returns in under 2 s |

## Report

Put the files in the PR or the milestone issue: `samples.txt`, `daemon.log`, the clip list with `ffprobe` result, the GPU (`nvidia-smi --query-gpu=name,driver_version --format=csv`), the session type, the commit hash. State pass or fail for each row of the table. A failure of one row fails the soak; log an issue with the sample at the first bad value.
