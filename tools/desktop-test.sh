#!/bin/bash
# Real desktop test: full-screen YouTube in Firefox, the release daemon
# records the desktop, then one clip and the 3 Shrink sizes of the Discord limits.
# Usage: tools/desktop-test.sh [seconds of video before the clip, default 75]
# It opens a new window in your running Firefox and closes it at the end.
# Needs: a KDE or other Wayland session with a saved portal restore token
# (run the daemon once by hand to grant it), firefox, ydotool with access
# to /dev/uinput, ffprobe, nvidia-smi (optional), a release build:
#   cargo build --release -p revry-daemon -p revry-cli
# Output: /tmp/revry-desk/ (clips, metrics.txt, daemon.log, desktop.png).
set -u
WAIT=${1:-75}
REPO=$(cd "$(dirname "$0")/.." && pwd)
BIN=$REPO/target/release
D=/tmp/revry-desk
VIDEOS=(LXb3EKWsInQ aqz-KE-bpKQ 1La4QzGeaaQ njX2bu-_Vw4 eRsGyueVLvQ R6MlUcmOul8)
PIDS=()

cleanup() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done
  wait 2>/dev/null
}
trap cleanup EXIT

rm -rf $D; mkdir -p $D/clips
cat > $D/config.toml <<EOF
save_dir = "$D/clips"
container = "mkv"
audio_split = true
save_cue = false
notify = false

[capture]
mode = "desktop"
monitor = "1"
EOF

# Keep the screen awake for the run.
if command -v kde-inhibit > /dev/null; then
  kde-inhibit --power --screenSaver sleep 3600 &
else
  systemd-inhibit --what=idle:sleep --why="revry desktop test" sleep 3600 &
fi
PIDS+=($!)

# ydotool types the tab switches into the test Firefox.
export YDOTOOL_SOCKET=$D/ydotool.sock
ydotoold --socket-path=$YDOTOOL_SOCKET --socket-perm=0600 > $D/ydotoold.log 2>&1 &
PIDS+=($!)

# 3 random videos in a new window of your own Firefox, one tab each.
# "f" puts the YouTube player of the shown tab in full screen.
URLS=()
for id in $(printf '%s\n' "${VIDEOS[@]}" | shuf -n 3); do
  URLS+=("https://www.youtube.com/watch?v=$id")
done
printf '%s\n' "${URLS[@]}" > $D/videos.txt
firefox --new-window "${URLS[0]}" > $D/firefox.log 2>&1
sleep 4
for u in "${URLS[@]:1}"; do firefox --new-tab "$u" >> $D/firefox.log 2>&1; sleep 2; done
sleep 6
ydotool key 33:1 33:0 > /dev/null 2>&1   # f

"$BIN/revry-daemon" --config $D/config.toml > $D/daemon.log 2>&1 &
DAEMON=$!
PIDS+=($DAEMON)
# Without a valid restore token the portal asks for a screen. Wait for it.
for _ in $(seq 120); do
  "$BIN/revry" status 2>/dev/null | grep -q "buffering: true" && break
  sleep 1
done
"$BIN/revry" status | grep -q "buffering: true" ||
  { echo "capture did not start: answer the screen share dialog"; exit 1; }

# Metrics every 5 s: daemon CPU (% of one core over the step), memory,
# GPU, and the daemon status.
(
  echo "t_s cpu_pct rss_mb anon_mb gpu_pct enc_pct drops" > $D/metrics.txt
  hz=$(getconf CLK_TCK); prev=0; t=0
  while kill -0 $DAEMON 2>/dev/null; do
    ticks=$(awk '{print $14+$15}' /proc/$DAEMON/stat)
    cpu=$(( (ticks - prev) * 100 / hz / 5 )); prev=$ticks
    rss=$(awk '/VmRSS/{print int($2/1024)}' /proc/$DAEMON/status)
    anon=$(awk '/RssAnon/{print int($2/1024)}' /proc/$DAEMON/status)
    gpu=$(nvidia-smi --query-gpu=utilization.gpu,utilization.encoder --format=csv,noheader,nounits 2>/dev/null | tr -d ' ' | tr ',' ' ')
    drops=$("$BIN/revry" status 2>/dev/null | awk '/drops/{print $2}')
    echo "$t $cpu $rss $anon ${gpu:-- -} ${drops:--}" >> $D/metrics.txt
    sleep 5; t=$((t + 5))
  done
) &
PIDS+=($!)

# Switch the tab each 20 s, so the clip shows more than one video.
for ((s = 0; s < WAIT; s += 20)); do
  sleep $(( WAIT - s < 20 ? WAIT - s : 20 ))
  ydotool key 29:1 15:1 15:0 29:0 > /dev/null 2>&1   # Ctrl+Tab
  sleep 2
  ydotool key 33:1 33:0 > /dev/null 2>&1   # f
done
spectacle -b -n -f -o $D/desktop.png > /dev/null 2>&1

CLIP=$("$BIN/revry" clip 2>&1 | tail -1)
echo "clip: $CLIP" | tee -a $D/result.txt
sleep 2
SRC=$(ls -t $D/clips/*.mkv | head -1)
for mb in 20 50 500; do
  # The daemon logs "shrink: <output> (<N> bytes, ...)" when a job ends.
  done_before=$(grep -c "shrink: .*bytes" $D/daemon.log)
  start=$(date +%s)
  "$BIN/revry" shrink "$SRC" --target $mb >> $D/result.txt 2>&1
  for _ in $(seq 300); do
    [ "$(grep -c "shrink: .*bytes" $D/daemon.log)" -gt "$done_before" ] && break
    grep -q "ERROR" $D/daemon.log && break
    sleep 1
  done
  echo "shrink $mb MB: $(( $(date +%s) - start )) s" | tee -a $D/result.txt
done
# Leave full screen and close the test window (Ctrl+Shift+W).
ydotool key 1:1 1:0 > /dev/null 2>&1   # Escape
sleep 1
ydotool key 29:1 42:1 17:1 17:0 42:0 29:0 > /dev/null 2>&1
for f in $D/clips/*; do
  echo "== $(basename "$f") $(du -h "$f" | cut -f1)"
  ffprobe -v error -show_entries stream=codec_type,codec_name,width,height,avg_frame_rate,bit_rate -show_entries format=duration,bit_rate -of compact "$f"
done | tee -a $D/result.txt
# The GPU path must hold: a failed DMA-BUF import falls back to SHM and
# costs about 8 times the CPU.
if grep -q "DMA-BUF import failed" $D/daemon.log; then
  echo "FAIL: DMA-BUF import failed, capture used SHM:" | tee -a $D/result.txt
  grep -m 3 "DMA-BUF import failed" $D/daemon.log | tee -a $D/result.txt
fi
echo DESKTOP-TEST-DONE
