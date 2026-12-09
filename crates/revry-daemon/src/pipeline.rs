//! The capture, encode and buffer pipeline.
//!
//! Threads:
//! - video source: `CaptureSource` (or the synthetic pattern) sends
//!   frames over a bounded channel. When the channel is full, the source
//!   drops the frame and counts it, so capture never blocks.
//! - video encode: converts each frame, opens the encoder on the first
//!   frame (and again when the size or the frame kind changes), pushes
//!   packets to the `ReplayBuffer` (stream 0). A DMA-BUF frame goes to the
//!   GPU importer. The encoder then takes GPU frames. With no importer,
//!   the capture offers SHM only.
//! - audio source: PipeWire (`AudioCapture`) or synthetic sine tones.
//! - audio encode: mixes the chunks into 20 ms blocks per track and
//!   pushes Opus packets to the same buffer (streams 1..).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver as FrameRx, RecvTimeoutError, Sender as FrameTx, TrySendError};
use revry_audio::{AudioCapture, AudioChunk, Mixer, RoutingRules, Track};
use revry_capture::frame::{drm, monotonic_ns};
use revry_capture::x11::X11Capture;
use revry_capture::{
    CaptureConfig, CaptureError, CaptureSource, CapturedFrame, DmaBufFormats, FrameData,
};
use revry_core::GpuProfile;
use revry_encode::{
    AudioEncoder, BackendPreference, Encoder, GpuFrame, Importer, ReplayBuffer, Snapshot,
    StreamParams, VideoFrame, candidates,
};

use crate::convert::{to_dmabuf, to_video_frame};

/// Frames that wait for the encoder. More frames are dropped.
const VIDEO_QUEUE: usize = 3;
/// Audio chunks that wait for the mixer.
const AUDIO_QUEUE: usize = 256;
/// How long the mixer waits for late chunks.
const MIX_LATENCY_NS: i64 = 100_000_000;

/// Size and rate of the synthetic test pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyntheticVideo {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl Default for SyntheticVideo {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 30,
        }
    }
}

/// Where frames and audio come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Screen capture and PipeWire audio.
    Capture,
    /// A moving test pattern and sine tones (development).
    Synthetic(SyntheticVideo),
}

/// Everything the pipeline needs to start.
#[derive(Debug, Clone)]
pub struct PipelineSpec {
    pub profile: GpuProfile,
    pub preference: BackendPreference,
    pub buffer_seconds: u32,
    pub routing: RoutingRules,
    pub audio_bitrate: u32,
    pub source: Source,
    /// Zero-based monitor index from `capture.monitor`. `None`: active.
    pub monitor: Option<usize>,
}

/// Why a pipeline did not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// The user cancelled the portal dialog. A retry would ask again.
    Cancelled(String),
    Failed(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Cancelled(m) | Self::Failed(m)) = self;
        f.write_str(m)
    }
}

impl From<String> for StartError {
    fn from(m: String) -> Self {
        Self::Failed(m)
    }
}

impl From<CaptureError> for StartError {
    fn from(e: CaptureError) -> Self {
        // `ashpd` words a closed dialog as "Portal request was cancelled".
        match &e {
            CaptureError::Portal(m) if m.contains("was cancelled") => {
                Self::Cancelled(e.to_string())
            }
            _ => Self::Failed(e.to_string()),
        }
    }
}

/// Logs at most once in each period and counts the rest.
pub struct RateLog {
    period: Duration,
    last: Option<Instant>,
    suppressed: u64,
}

impl RateLog {
    pub fn new(period: Duration) -> Self {
        Self {
            period,
            last: None,
            suppressed: 0,
        }
    }

    /// Calls `f` with the count of suppressed events if the period passed.
    pub fn log(&mut self, f: impl FnOnce(u64)) {
        let now = Instant::now();
        if self
            .last
            .is_none_or(|l| now.duration_since(l) >= self.period)
        {
            f(self.suppressed);
            self.last = Some(now);
            self.suppressed = 0;
        } else {
            self.suppressed += 1;
        }
    }
}

/// The buffer and the stream list of a pipeline.
#[derive(Clone)]
pub struct BufferHandle {
    pub buffer: Arc<ReplayBuffer>,
    /// Index 0 is video (empty until the first frame), then audio tracks.
    streams: Arc<Mutex<Vec<Option<StreamParams>>>>,
}

impl BufferHandle {
    pub(crate) fn new(buffer: Arc<ReplayBuffer>, streams: Vec<Option<StreamParams>>) -> Self {
        Self {
            buffer,
            streams: Arc::new(Mutex::new(streams)),
        }
    }

    /// True once the buffer holds a packet.
    pub fn has_output(&self) -> bool {
        !self.buffer.is_empty()
    }

    /// A copy of the buffer and its stream list, or `None` before the
    /// video encoder opened.
    pub fn snapshot(&self) -> Option<(Snapshot, Vec<StreamParams>)> {
        let streams: Option<Vec<StreamParams>> = lock(&self.streams).iter().cloned().collect();
        let snap = self.buffer.snapshot();
        streams
            .filter(|_| !snap.packets.is_empty())
            .map(|s| (snap, s))
    }

    /// Seconds of content in the buffer.
    pub fn seconds(&self) -> u32 {
        u32::try_from(self.buffer.duration() / 1_000_000).unwrap_or(u32::MAX)
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Shared flags of the pipeline threads.
struct Flags {
    stop: AtomicBool,
    /// A thread stopped by itself (capture or encoder error).
    failed: AtomicBool,
    /// Frames dropped before the encoder (synthetic source and DMA-BUF).
    drops: AtomicU64,
}

/// A running pipeline.
pub struct Pipeline {
    handle: BufferHandle,
    flags: Arc<Flags>,
    capture: Option<Arc<Mutex<CaptureSource>>>,
    audio: Option<AudioCapture>,
    threads: Vec<JoinHandle<()>>,
}

impl Pipeline {
    /// Open the audio encoders, start the sources and the encode threads.
    pub fn start(spec: &PipelineSpec) -> Result<Self, StartError> {
        let buffer = Arc::new(ReplayBuffer::new(spec.buffer_seconds, 0));
        let tracks = spec.routing.tracks();
        let mut audio_encoders = Vec::new();
        let mut streams = vec![None];
        for (i, t) in tracks.iter().enumerate() {
            let enc = AudioEncoder::open(spec.audio_bitrate, i + 1, t.title())
                .map_err(|e| format!("audio encoder: {e}"))?;
            streams.push(Some(enc.stream_params().clone()));
            audio_encoders.push((*t, enc));
        }
        let candidates = candidates(&spec.profile, u32::MAX, spec.preference)
            .map_err(|e| format!("encoder candidates: {e}"))?;
        let handle = BufferHandle::new(buffer, streams);
        let flags = Arc::new(Flags {
            stop: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            drops: AtomicU64::new(0),
        });
        let mut p = Self {
            handle: handle.clone(),
            flags: Arc::clone(&flags),
            capture: None,
            audio: None,
            threads: Vec::new(),
        };

        let (frame_tx, frame_rx) = crossbeam_channel::bounded(VIDEO_QUEUE);
        let (chunk_tx, chunk_rx) = mpsc::sync_channel(AUDIO_QUEUE);
        let mut importer = None;
        let fps = match spec.source {
            Source::Capture => {
                let x11_fps = spec.profile.recommended.fps;
                let mut cap = CaptureSource::detect(CaptureConfig { x11_fps })?;
                if let Some(index) = spec.monitor {
                    if matches!(cap, CaptureSource::X11(_)) {
                        match crate::monitor::x11_region(index) {
                            Some(r) => cap = CaptureSource::X11(X11Capture::new(x11_fps, Some(r))),
                            None => log::warn!(
                                "capture.monitor: monitor {} not found; capture the whole screen",
                                index + 1
                            ),
                        }
                    } else {
                        log::warn!(
                            "capture.monitor: the portal dialog picks the monitor on Wayland"
                        );
                    }
                }
                importer = open_importer(spec, &mut cap);
                cap.start(frame_tx)?;
                log::info!("capture: {:?} backend", cap.kind());
                p.capture = Some(Arc::new(Mutex::new(cap)));
                match AudioCapture::start(spec.routing.clone(), chunk_tx) {
                    Ok(a) => p.audio = Some(a),
                    Err(e) => log::warn!("audio capture: {e}; audio tracks stay silent"),
                }
                spec.profile.recommended.fps
            }
            Source::Synthetic(v) => {
                let f = Arc::clone(&flags);
                p.spawn("revry-synth-video", move || {
                    synthetic_video(v, &frame_tx, &f)
                })?;
                let f = Arc::clone(&flags);
                let t = tracks.clone();
                p.spawn("revry-synth-audio", move || {
                    synthetic_audio(&t, &chunk_tx, &f)
                })?;
                v.fps
            }
        };

        let (h, f, cap) = (handle.clone(), Arc::clone(&flags), p.capture.clone());
        p.spawn("revry-video-enc", move || {
            video_loop(
                &frame_rx,
                &candidates,
                fps,
                importer,
                &h,
                &f,
                cap.as_deref(),
            )
        })?;
        let (h, f) = (handle, Arc::clone(&flags));
        p.spawn("revry-audio-enc", move || {
            audio_loop(&chunk_rx, &tracks, audio_encoders, &h, &f)
        })?;
        Ok(p)
    }

    fn spawn(&mut self, name: &str, f: impl FnOnce() + Send + 'static) -> Result<(), StartError> {
        let t = std::thread::Builder::new()
            .name(name.into())
            .spawn(f)
            .map_err(|e| StartError::Failed(format!("thread {name}: {e}")))?;
        self.threads.push(t);
        Ok(())
    }

    /// The buffer of this pipeline.
    pub fn handle(&self) -> &BufferHandle {
        &self.handle
    }

    /// True when a thread stopped by itself. The owner restarts it.
    pub fn failed(&self) -> bool {
        self.flags.failed.load(Ordering::Relaxed)
    }

    /// Dropped video frames: before the encoder and in the capture backend.
    pub fn drops(&self) -> u64 {
        let capture = self
            .capture
            .as_ref()
            .map_or(0, |c| lock(c).diagnostics().dropped);
        self.flags.drops.load(Ordering::Relaxed) + capture
    }

    /// Stop all threads. The buffer stays readable through the handle.
    pub fn stop(mut self) -> BufferHandle {
        self.shutdown();
        self.handle.clone()
    }

    fn shutdown(&mut self) {
        self.flags.stop.store(true, Ordering::Relaxed);
        if let Some(c) = self.capture.take() {
            lock(&c).stop();
        }
        if let Some(a) = self.audio.take() {
            a.stop();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Opens the GPU importer of the profile vendor and gives the capture the
/// DMA-BUF formats that it can import. Without an importer the capture
/// offers SHM only.
fn open_importer(spec: &PipelineSpec, cap: &mut CaptureSource) -> Option<Importer> {
    // Only the Wayland stream takes DMA-BUF.
    if spec.preference == BackendPreference::Software || !matches!(cap, CaptureSource::Wayland(_)) {
        return None;
    }
    let vendor = spec.profile.architecture.vendor;
    let importer = match Importer::open(vendor) {
        Ok(i) => i,
        Err(e) => {
            log::info!("DMA-BUF import is off ({vendor:?}: {e}); capture uses SHM");
            return None;
        }
    };
    let formats = DmaBufFormats::query(|fourcc| importer.modifiers(fourcc));
    if formats.is_empty() {
        log::info!("DMA-BUF import is off: no importable modifier; capture uses SHM");
        return None;
    }
    log::info!("DMA-BUF import: {importer:?}");
    cap.set_dmabuf_formats(formats);
    Some(importer)
}

/// One frame for the encoder.
enum Input<'a> {
    Cpu(VideoFrame<'a>),
    Gpu(GpuFrame),
}

impl Input<'_> {
    fn pts_ns(&self) -> i64 {
        match self {
            Self::Cpu(v) => v.pts_ns,
            Self::Gpu(g) => g.pts_ns,
        }
    }

    fn size(&self) -> (u32, u32) {
        match self {
            Self::Cpu(v) => (v.width, v.height),
            Self::Gpu(g) => (g.width(), g.height()),
        }
    }

    fn is_gpu(&self) -> bool {
        matches!(self, Self::Gpu(_))
    }
}

/// Consecutive import failures that are not a rejected buffer. After this
/// many the importer counts as broken and the capture goes to SHM.
const TRANSIENT_FAILURES: u32 = 30;

/// What to do after one failed import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportAction {
    /// Drop the frame. The next frame can work (memory, a resize).
    Skip,
    /// The driver rejects this modifier. Stop offering it.
    DropModifier,
    /// The importer fails again and again. Stop offering DMA-BUF.
    DropAll,
}

/// `rejected`: the buffer itself is the cause. `streak`: failures in a row,
/// this one included.
fn import_action(rejected: bool, streak: u32) -> ImportAction {
    if rejected {
        ImportAction::DropModifier
    } else if streak >= TRANSIENT_FAILURES {
        ImportAction::DropAll
    } else {
        ImportAction::Skip
    }
}

/// Imports a DMA-BUF frame. On a failure it counts the drop and, when
/// `import_action` says so, tells the capture to stop offering the
/// modifier (or all modifiers), so the stream settles on a format that
/// works.
fn import_dmabuf(
    frame: &CapturedFrame,
    importer: Option<&mut Importer>,
    flags: &Flags,
    capture: Option<&Mutex<CaptureSource>>,
    err_log: &mut RateLog,
    streak: &mut u32,
) -> Option<GpuFrame> {
    let modifier = match &frame.data {
        FrameData::DmaBuf { modifier, .. } => Some(*modifier),
        FrameData::Shm { .. } => None,
    };
    let result = match (importer, to_dmabuf(frame)) {
        (Some(i), Some(d)) => i
            .import(&d, i64::try_from(frame.pts_ns).unwrap_or(i64::MAX))
            .map_err(|e| (e.msg, Some(e.rejected))),
        (None, _) => Err(("no importer".to_string(), None)),
        (_, None) => Err(("bad DMA-BUF plane list".to_string(), Some(true))),
    };
    match result {
        Ok(g) => {
            *streak = 0;
            Some(g)
        }
        // `rejected` is `None` when there is no importer.
        Err((e, rejected)) => {
            flags.drops.fetch_add(1, Ordering::Relaxed);
            *streak += 1;
            let report = match rejected {
                None => Some(None),
                Some(r) => match import_action(r, *streak) {
                    ImportAction::Skip => None,
                    ImportAction::DropModifier => Some(modifier),
                    ImportAction::DropAll => Some(None),
                },
            };
            if let (Some(m), Some(c)) = (report, capture) {
                lock(c).report_dmabuf_failure(m);
            }
            err_log.log(|n| log::warn!("video: DMA-BUF import failed: {e} (+{n} more)"));
            None
        }
    }
}

fn video_loop(
    rx: &FrameRx<CapturedFrame>,
    candidates: &[revry_encode::Candidate],
    fps: u32,
    mut importer: Option<Importer>,
    handle: &BufferHandle,
    flags: &Flags,
    capture: Option<&Mutex<CaptureSource>>,
) {
    let mut encoder: Option<Encoder> = None;
    let mut scratch = Vec::new();
    let mut last_pts = i64::MIN;
    let mut err_log = RateLog::new(Duration::from_secs(5));
    let mut import_streak = 0u32;
    while !flags.stop.load(Ordering::Relaxed) {
        let frame = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(f) => f,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                if !flags.stop.load(Ordering::Relaxed) {
                    let cause = capture
                        .and_then(|c| lock(c).take_error())
                        .map_or_else(|| "source closed".to_string(), |e| e.to_string());
                    log::error!("video: capture stopped: {cause}");
                    flags.failed.store(true, Ordering::Relaxed);
                }
                return;
            }
        };
        let input = if matches!(frame.data, FrameData::DmaBuf { .. }) {
            let gpu = import_dmabuf(
                &frame,
                importer.as_mut(),
                flags,
                capture,
                &mut err_log,
                &mut import_streak,
            );
            // The import is complete: the buffer goes back to the producer.
            drop(frame);
            match gpu {
                Some(g) => Input::Gpu(g),
                None => continue,
            }
        } else {
            match to_video_frame(&frame, &mut scratch) {
                Ok(v) => Input::Cpu(v),
                Err(e) => {
                    flags.drops.fetch_add(1, Ordering::Relaxed);
                    err_log.log(|n| log::warn!("video: frame skipped: {e:?} (+{n} more)"));
                    continue;
                }
            }
        };
        if input.pts_ns() <= last_pts {
            continue;
        }
        last_pts = input.pts_ns();
        let (width, height) = input.size();
        if encoder
            .as_ref()
            .is_some_and(|e| e.is_gpu() != input.is_gpu())
        {
            // The capture changed between DMA-BUF and SHM. The streams of
            // the two encoders do not fit together.
            log::info!("video: frame kind changed; encoder opens again");
            handle.buffer.clear();
            lock(&handle.streams)[0] = None;
            encoder = None;
            last_pts = input.pts_ns();
        }
        if encoder.is_none() {
            let opened = match &input {
                Input::Cpu(_) => Encoder::open(candidates, width, height, fps),
                Input::Gpu(g) => Encoder::open_gpu(candidates, g, fps),
            };
            match opened {
                Ok(e) => {
                    log::info!(
                        "video: {} {width}x{height} @ {fps}{}",
                        e.candidate().encoder,
                        if e.is_gpu() { " (GPU frames)" } else { "" }
                    );
                    lock(&handle.streams)[0] = Some(e.stream_params().clone());
                    encoder = Some(e);
                }
                Err(e) if input.is_gpu() => {
                    // The encoder cannot take the imported frames. The
                    // capture goes back to SHM.
                    log::error!("video: GPU frames: {e}; capture uses SHM");
                    importer = None;
                    if let Some(c) = capture {
                        lock(c).report_dmabuf_failure(None);
                    }
                    last_pts = i64::MIN;
                    continue;
                }
                Err(e) => {
                    log::error!("video: {e}");
                    flags.failed.store(true, Ordering::Relaxed);
                    return;
                }
            }
        }
        let enc = encoder.as_mut().expect("encoder is open");
        let encoded = match input {
            Input::Cpu(vf) => enc.encode(&vf),
            Input::Gpu(g) => enc.encode_gpu(g),
        };
        match encoded {
            Ok(packets) => packets.into_iter().for_each(|p| handle.buffer.push(p)),
            Err(revry_encode::EncodeError::BadFrame(m)) => {
                // The capture size changed. Old packets do not fit the new
                // stream parameters, so the buffer starts again.
                log::info!("video: {m}; encoder opens again");
                handle.buffer.clear();
                lock(&handle.streams)[0] = None;
                encoder = None;
                last_pts = i64::MIN;
            }
            Err(e) => err_log.log(|n| log::warn!("video: encode: {e} (+{n} more)")),
        }
    }
}

fn audio_loop(
    rx: &Receiver<AudioChunk>,
    tracks: &[Track],
    mut encoders: Vec<(Track, AudioEncoder)>,
    handle: &BufferHandle,
    flags: &Flags,
) {
    let mut mixer = Mixer::new(tracks, revry_audio::monotonic_ns(), MIX_LATENCY_NS);
    let mut err_log = RateLog::new(Duration::from_secs(5));
    while !flags.stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(c) => mixer.push(c.node_id, c.track, c.pts_ns, &c.samples),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // Without a source, the tracks stay silent but continuous.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                std::thread::sleep(Duration::from_millis(10))
            }
        }
        while let Ok(c) = rx.try_recv() {
            mixer.push(c.node_id, c.track, c.pts_ns, &c.samples);
        }
        for block in mixer.pop_ready(revry_audio::monotonic_ns()) {
            let Some((_, enc)) = encoders.iter_mut().find(|(t, _)| *t == block.track) else {
                continue;
            };
            match enc.encode(block.pts_ns, &block.samples) {
                Ok(packets) => packets.into_iter().for_each(|p| handle.buffer.push(p)),
                Err(e) => err_log.log(|n| log::warn!("audio: encode: {e} (+{n} more)")),
            }
        }
    }
}

/// Fill an NV12 frame with moving diagonal bars and a sliding block.
pub fn pattern_nv12(w: usize, h: usize, i: u64, out: &mut Vec<u8>) {
    out.clear();
    out.resize(w * h + w * h.div_ceil(2), 0);
    let shift = (i * 4) as usize;
    let (y, uv) = out.split_at_mut(w * h);
    let block_x = (i as usize * 8) % w.max(1);
    for (r, row) in y.chunks_mut(w).enumerate() {
        for (c, px) in row.iter_mut().enumerate() {
            let in_block = c >= block_x && c < block_x + w / 8 && r > h / 3 && r < 2 * h / 3;
            *px = if in_block {
                235
            } else {
                (((c + r + shift) / 16 % 2) * 120 + 40) as u8
            };
        }
    }
    for (r, row) in uv.chunks_mut(w).enumerate() {
        for pair in row.chunks_exact_mut(2) {
            pair[0] = (64 + (r + shift / 2) % 128) as u8;
            pair[1] = (192 - (i as usize % 128)) as u8;
        }
    }
}

fn synthetic_video(v: SyntheticVideo, tx: &FrameTx<CapturedFrame>, flags: &Flags) {
    let period = Duration::from_nanos(1_000_000_000 / u64::from(v.fps.max(1)));
    let (w, h) = (v.width as usize, v.height as usize);
    let mut next = Instant::now();
    let mut drop_log = RateLog::new(Duration::from_secs(5));
    for i in 0u64.. {
        if flags.stop.load(Ordering::Relaxed) {
            return;
        }
        let mut bytes = Vec::new();
        pattern_nv12(w, h, i, &mut bytes);
        let frame = CapturedFrame {
            width: v.width,
            height: v.height,
            format: drm::NV12,
            spa_format: None,
            pts_ns: monotonic_ns(),
            data: FrameData::Shm {
                bytes,
                stride: v.width,
            },
        };
        match tx.try_send(frame) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                let total = flags.drops.fetch_add(1, Ordering::Relaxed) + 1;
                drop_log.log(|_| log::warn!("video: encoder is late, {total} frames dropped"));
            }
            Err(TrySendError::Disconnected(_)) => return,
        }
        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}

fn synthetic_audio(tracks: &[Track], tx: &SyncSender<AudioChunk>, flags: &Flags) {
    const CHUNK: usize = 480; // 10 ms
    let rate = revry_audio::SAMPLE_RATE as f32;
    let mut pos = 0u64;
    let start = revry_audio::monotonic_ns();
    let mut next = Instant::now();
    while !flags.stop.load(Ordering::Relaxed) {
        let pts = start + (pos as i64 * 1_000_000_000) / i64::from(revry_audio::SAMPLE_RATE);
        for (i, &track) in tracks.iter().enumerate() {
            let freq = 220.0 * (i as f32 + 2.0);
            let samples: Vec<f32> = (0..CHUNK)
                .flat_map(|n| {
                    let t = (pos + n as u64) as f32 / rate;
                    let s = 0.2 * (2.0 * std::f32::consts::PI * freq * t).sin();
                    [s, s]
                })
                .collect();
            let chunk = AudioChunk {
                node_id: i as u32 + 1,
                track,
                pts_ns: pts,
                samples,
            };
            if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(chunk) {
                return;
            }
        }
        pos += CHUNK as u64;
        next += Duration::from_millis(10);
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_has_nv12_size_and_moves() {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        pattern_nv12(64, 36, 0, &mut a);
        pattern_nv12(64, 36, 5, &mut b);
        assert_eq!(a.len(), 64 * 36 * 3 / 2);
        assert_ne!(a, b);
    }

    #[test]
    fn only_a_rejected_buffer_drops_the_modifier() {
        assert_eq!(import_action(true, 1), ImportAction::DropModifier);
        // A transient failure keeps the modifier ...
        assert_eq!(import_action(false, 1), ImportAction::Skip);
        assert_eq!(
            import_action(false, TRANSIENT_FAILURES - 1),
            ImportAction::Skip
        );
        // ... until it repeats so often that the importer is broken.
        assert_eq!(
            import_action(false, TRANSIENT_FAILURES),
            ImportAction::DropAll
        );
    }

    #[test]
    fn rate_log_suppresses() {
        let mut l = RateLog::new(Duration::from_secs(60));
        let mut calls = Vec::new();
        for _ in 0..5 {
            l.log(|n| calls.push(n));
        }
        assert_eq!(calls, vec![0]);
        assert_eq!(l.suppressed, 4);
    }
}
