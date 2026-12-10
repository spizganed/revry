//! The capture, encode and buffer pipeline.
//!
//! Threads:
//! - video source: `CaptureSource` (or the synthetic pattern) sends
//!   frames over a bounded channel. When the channel is full, the source
//!   drops the frame and counts it, so capture never blocks.
//! - video encode: paces the frames to the target frame rate (see
//!   `VideoLoop`), converts each frame, opens the encoder on the first
//!   frame (and again when the size or the frame kind changes), pushes
//!   packets to the `ReplayBuffer` (stream 0). A DMA-BUF frame goes to the
//!   GPU importer. The encoder then takes GPU frames. With no importer,
//!   the capture offers SHM only.
//! - audio source: PipeWire (`AudioCapture`) or synthetic sine tones. The
//!   `revry-audio` thread starts the PipeWire capture again after a failed
//!   start or a lost connection, with a growing delay.
//! - audio encode: mixes the chunks into 20 ms blocks per track and
//!   pushes Opus packets to the same buffer (streams 1..). A track that
//!   stays silent reuses one silent packet and does not encode.
//!
//! Each thread holds an [`ExitGuard`]: a thread that ends before the stop
//! (an error or a panic) marks the pipeline as failed, and the daemon
//! starts a new one.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver as FrameRx, RecvTimeoutError, Sender as FrameTx, TrySendError};
use revry_audio::{AudioCapture, AudioChunk, Mixer, RoutingRules, Track};
pub use revry_capture::Cancel;
use revry_capture::frame::{drm, monotonic_ns};
use revry_capture::x11::{MonitorSelect, X11Capture};
use revry_capture::{
    CaptureConfig, CaptureError, CaptureSource, CapturedFrame, DmaBufFormats, FrameData, FramePacer,
};
use revry_core::GpuProfile;
use revry_encode::{
    AudioEncoder, BackendPreference, EncodedPacket, Encoder, GpuFrame, Importer, ReplayBuffer,
    Snapshot, StreamParams, VideoFrame, candidates,
};

use crate::backoff::Backoff;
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
    /// X11 monitor selection from `capture.monitor`. Ignored on Wayland.
    pub monitor: MonitorSelect,
    /// Allowlist app names from `capture.apps`, used as Wayland focus fallback.
    pub allowlist_apps: Vec<String>,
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
            CaptureError::NoStream | CaptureError::ShareEnded => Self::Cancelled(e.to_string()),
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
    /// The last field, so it drops after `buffer`.
    _trim: Arc<TrimOnDrop>,
}

/// Gives the free heap memory back to the system when the last handle of
/// a buffer drops (see [`trim_heap`]).
struct TrimOnDrop;

impl Drop for TrimOnDrop {
    fn drop(&mut self) {
        trim_heap();
    }
}

/// How often the video thread gives free heap memory back to the system.
const TRIM_PERIOD: Duration = Duration::from_secs(10);

/// Gives the free pages of all malloc arenas back to the system.
///
/// The encode threads allocate the packets in their malloc arenas, and the
/// buffer frees the oldest packets as new ones come. glibc keeps freed
/// pages resident, and the holes between live packets of other sizes
/// stay. Thus RSS rises above the live data by a varying amount. After a
/// restart (a pause and a resume) the kept old buffer and the new buffer
/// live together for some seconds, and RSS stays at that peak. A trim
/// after each buffer drop and every `TRIM_PERIOD` keeps RSS at the live
/// data.
fn trim_heap() {
    #[cfg(target_env = "gnu")]
    // SAFETY: malloc_trim only releases free heap pages.
    unsafe {
        libc::malloc_trim(0);
    }
}

impl BufferHandle {
    pub(crate) fn new(buffer: Arc<ReplayBuffer>, streams: Vec<Option<StreamParams>>) -> Self {
        Self {
            buffer,
            streams: Arc::new(Mutex::new(streams)),
            _trim: Arc::new(TrimOnDrop),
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
#[derive(Default)]
struct Flags {
    stop: AtomicBool,
    /// A thread stopped by itself (capture or encoder error, panic).
    failed: AtomicBool,
    /// The user stopped the screen share. A new start would ask again.
    share_ended: AtomicBool,
    /// Frames dropped before the encoder (synthetic source and DMA-BUF).
    drops: AtomicU64,
}

/// Held by each pipeline thread. When the thread ends before the stop,
/// also by a panic, the drop marks the pipeline as failed.
struct ExitGuard(Arc<Flags>);

impl Drop for ExitGuard {
    fn drop(&mut self) {
        if !self.0.stop.load(Ordering::Relaxed) {
            self.0.failed.store(true, Ordering::Relaxed);
        }
    }
}

/// Starts a pipeline thread that holds an [`ExitGuard`].
fn spawn_guarded(
    name: &str,
    flags: &Arc<Flags>,
    f: impl FnOnce() + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    let guard = ExitGuard(Arc::clone(flags));
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _guard = guard;
            f();
        })
}

/// A running pipeline.
pub struct Pipeline {
    handle: BufferHandle,
    flags: Arc<Flags>,
    capture: Option<Arc<Mutex<CaptureSource>>>,
    threads: Vec<JoinHandle<()>>,
}

impl Pipeline {
    /// Open the audio encoders, start the sources and the encode threads.
    /// `cancel` ends a capture start that waits for the portal dialog.
    pub fn start(spec: &PipelineSpec, cancel: &Cancel) -> Result<Self, StartError> {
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
        if !spec
            .profile
            .recommended
            .buffer_storage
            .eq_ignore_ascii_case("ram")
        {
            log::warn!(
                "profile buffer_storage '{}' is not supported yet; using RAM",
                spec.profile.recommended.buffer_storage
            );
        }
        let max_resolution = spec.profile.recommended.max_resolution_bounds();
        let candidates = candidates(&spec.profile, u32::MAX, spec.preference)
            .map_err(|e| format!("encoder candidates: {e}"))?;
        let handle = BufferHandle::new(buffer, streams);
        let flags = Arc::new(Flags::default());
        let mut p = Self {
            handle: handle.clone(),
            flags: Arc::clone(&flags),
            capture: None,
            threads: Vec::new(),
        };

        let (frame_tx, frame_rx) = crossbeam_channel::bounded(VIDEO_QUEUE);
        let (chunk_tx, chunk_rx) = mpsc::sync_channel(AUDIO_QUEUE);
        let mut importer = None;
        let fps = match spec.source {
            Source::Capture => {
                let fps = spec.profile.recommended.fps;
                let mut cap = CaptureSource::detect(CaptureConfig { fps })?;
                if matches!(cap, CaptureSource::X11(_)) {
                    cap = CaptureSource::X11(X11Capture::with_monitor(fps, spec.monitor));
                } else if matches!(spec.monitor, MonitorSelect::Index(_)) {
                    log::warn!("capture.monitor: the portal dialog picks the monitor on Wayland");
                }
                importer = open_importer(spec, &mut cap);
                cap.start(frame_tx, cancel)?;
                log::info!("capture: {:?} backend", cap.kind());
                p.capture = Some(Arc::new(Mutex::new(cap)));
                let (routing, apps, f) = (
                    spec.routing.clone(),
                    spec.allowlist_apps.clone(),
                    Arc::clone(&flags),
                );
                p.spawn("revry-audio-run", move || {
                    audio_capture(&routing, &apps, &chunk_tx, &f)
                })?;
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
                max_resolution,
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
        let t = spawn_guarded(name, &self.flags, f)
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

    /// True when the pipeline failed because the user stopped the screen
    /// share. The owner must not start again by itself.
    pub fn share_ended(&self) -> bool {
        self.flags.share_ended.load(Ordering::Relaxed)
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
    let mut importer = match Importer::open(vendor) {
        Ok(i) => i,
        Err(e) => {
            log::info!("DMA-BUF import is off ({vendor:?}: {e}); capture uses SHM");
            return None;
        }
    };
    importer.set_max_resolution(spec.profile.recommended.max_resolution_bounds());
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
    /// The pixels, and the buffer that holds them (the encoder shares it).
    Cpu(VideoFrame<'a>, Option<Arc<Vec<u8>>>),
    Gpu(GpuFrame),
}

impl Input<'_> {
    fn size(&self) -> (u32, u32) {
        match self {
            Self::Cpu(v, _) => (v.width, v.height),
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

/// Imports a DMA-BUF frame with the time `pts_ns`. On a failure it counts the drop and, when
/// `import_action` says so, tells the capture to stop offering the
/// modifier (or all modifiers), so the stream settles on a format that
/// works.
fn import_dmabuf(
    frame: &CapturedFrame,
    pts_ns: i64,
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
        (Some(i), Some(d)) => i.import(&d, pts_ns).map_err(|e| (e.msg, Some(e.rejected))),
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

/// A repeat waits this many frame periods after the start of its slot, so
/// a late new frame can still take the slot.
const REPEAT_GRACE_SLOTS: u64 = 2;
/// The most slots that one catch-up fills with repeats, in seconds of
/// frames. After a longer stall (a suspend) the older slots stay empty.
const MAX_CATCH_UP_SECONDS: u64 = 1;

/// The video encoder and the buffer that takes its packets.
struct VideoSink<'a> {
    candidates: &'a [revry_encode::Candidate],
    fps: u32,
    max_resolution: Option<(u32, u32)>,
    encoder: Option<Encoder>,
    handle: &'a BufferHandle,
    err_log: RateLog,
}

/// The result of one encode.
enum Encoded {
    Done,
    /// The encoder cannot take GPU frames. The capture must go to SHM.
    GpuRejected,
    /// No encoder opens. The pipeline stops.
    Fatal,
}

impl VideoSink<'_> {
    /// Encodes one frame. Opens the encoder on the first frame, and again
    /// when the size or the frame kind changes.
    fn encode(&mut self, input: Input<'_>) -> Encoded {
        let (width, height) = input.size();
        if self
            .encoder
            .as_ref()
            .is_some_and(|e| e.is_gpu() != input.is_gpu())
        {
            // The capture changed between DMA-BUF and SHM. The streams of
            // the two encoders do not fit together.
            log::info!("video: frame kind changed; encoder opens again");
            self.reset();
        }
        if self.encoder.is_none() {
            let fps = self.fps;
            let (out_w, out_h) = match (&input, self.max_resolution) {
                (Input::Cpu(..), Some((mw, mh))) => {
                    revry_core::cap_resolution(width, height, mw, mh)
                }
                _ => (width, height),
            };
            let opened = match &input {
                Input::Cpu(vf, _) => Encoder::open_scaled(
                    self.candidates,
                    vf.format,
                    width,
                    height,
                    out_w,
                    out_h,
                    fps,
                ),
                Input::Gpu(g) => Encoder::open_gpu(self.candidates, g, fps),
            };
            match opened {
                Ok(e) => {
                    let size = if (out_w, out_h) != (width, height) {
                        format!("{width}x{height} -> {out_w}x{out_h}")
                    } else {
                        format!("{out_w}x{out_h}")
                    };
                    log::info!(
                        "video: {} {size} @ {fps}{}",
                        e.candidate().encoder,
                        if e.is_gpu() { " (GPU frames)" } else { "" }
                    );
                    lock(&self.handle.streams)[0] = Some(e.stream_params().clone());
                    self.encoder = Some(e);
                }
                Err(e) if input.is_gpu() => {
                    log::error!("video: GPU frames: {e}; capture uses SHM");
                    return Encoded::GpuRejected;
                }
                Err(e) => {
                    log::error!("video: {e}");
                    return Encoded::Fatal;
                }
            }
        }
        let enc = self.encoder.as_mut().expect("encoder is open");
        let encoded = match input {
            Input::Cpu(vf, owner) => enc.encode_shared(&vf, owner.as_ref()),
            Input::Gpu(g) => enc.encode_gpu(g),
        };
        match encoded {
            Ok(packets) => {
                // The AV1 crop is known only after the first packet.
                if let Some(p) = enc.take_changed_params() {
                    lock(&self.handle.streams)[0] = Some(p);
                }
                packets.into_iter().for_each(|p| self.handle.buffer.push(p));
            }
            Err(revry_encode::EncodeError::BadFrame(m)) => {
                // The capture size changed.
                log::info!("video: {m}; encoder opens again");
                self.reset();
            }
            Err(e) => self
                .err_log
                .log(|n| log::warn!("video: encode: {e} (+{n} more)")),
        }
        Encoded::Done
    }

    /// Closes the encoder. Old packets do not fit the stream parameters of
    /// the next encoder, so the buffer starts again.
    fn reset(&mut self) {
        self.handle.buffer.clear();
        lock(&self.handle.streams)[0] = None;
        self.encoder = None;
    }
}

/// The frame that went to the encoder last. A slot with no new frame
/// encodes it again.
enum Held {
    Gpu(GpuFrame),
    /// An SHM frame.
    Cpu(CapturedFrame),
}

/// The video encode thread state.
///
/// The output has a constant frame rate: one frame in each slot of
/// `FramePacer`. A new frame takes its slot; a frame for a slot that has a
/// frame is dropped before the import. A slot that gets no new frame (a
/// static screen: the compositor sends no frames) encodes the last frame
/// again, `REPEAT_GRACE_SLOTS` periods after the slot starts. Thus the
/// packet count, the clip duration and the frame rate in the file agree.
struct VideoLoop<'a> {
    sink: VideoSink<'a>,
    importer: Option<Importer>,
    flags: &'a Flags,
    capture: Option<&'a Mutex<CaptureSource>>,
    pacer: FramePacer,
    held: Option<Held>,
    /// Slot of the last encoded frame, new or repeated.
    out_slot: Option<u64>,
    /// Capture time and arrival time of the last new frame. They map the
    /// frame clock to `Instant`.
    clock: Option<(u64, Instant)>,
    scratch: Vec<u8>,
    import_streak: u32,
    err_log: RateLog,
}

impl VideoLoop<'_> {
    /// The frame clock now, as the last new frame tells it.
    fn frame_clock_now(&self) -> Option<u64> {
        let (pts, at) = self.clock?;
        Some(pts.saturating_add(at.elapsed().as_nanos() as u64))
    }

    /// How long to wait for a new frame before the next repeat is due.
    fn wait(&self) -> Duration {
        const IDLE: Duration = Duration::from_millis(200);
        let (Some(out), Some(now), Some(_)) = (self.out_slot, self.frame_clock_now(), &self.held)
        else {
            return IDLE;
        };
        let due = self.pacer.slot_ns(out + 1) + REPEAT_GRACE_SLOTS * self.pacer.period_ns();
        Duration::from_nanos(due.saturating_sub(now)).min(IDLE)
    }

    /// Takes a new frame. Returns `false` when the pipeline must stop.
    fn on_frame(&mut self, frame: CapturedFrame) -> bool {
        let Some(slot) = self.pacer.accept(frame.pts_ns) else {
            return true;
        };
        if self.out_slot.is_some_and(|o| slot <= o) {
            // A repeat took the slot: the frame came too late.
            return true;
        }
        let (pts, arrived) = (frame.pts_ns, Instant::now());
        let slot_pts = i64::try_from(self.pacer.slot_ns(slot)).unwrap_or(i64::MAX);
        let held = if matches!(frame.data, FrameData::DmaBuf { .. }) {
            let gpu = import_dmabuf(
                &frame,
                slot_pts,
                self.importer.as_mut(),
                self.flags,
                self.capture,
                &mut self.err_log,
                &mut self.import_streak,
            );
            // The import is complete: the buffer goes back to the producer.
            drop(frame);
            match gpu {
                Some(g) => Held::Gpu(g),
                None => return true,
            }
        } else {
            Held::Cpu(frame)
        };
        // Slots between the last frame and this one repeat the last frame.
        if let Some(out) = self.out_slot {
            let from = (out + 1).max(slot.saturating_sub(self.max_catch_up()));
            for s in from..slot {
                if !self.emit(s) {
                    return false;
                }
            }
        }
        self.clock = Some((pts, arrived));
        self.held = Some(held);
        self.emit(slot)
    }

    fn max_catch_up(&self) -> u64 {
        MAX_CATCH_UP_SECONDS * u64::from(self.pacer.fps())
    }

    /// Encodes the repeats that are due. Returns `false` when the pipeline
    /// must stop.
    fn repeat_due(&mut self) -> bool {
        let (Some(out), Some(now), Some(_)) = (self.out_slot, self.frame_clock_now(), &self.held)
        else {
            return true;
        };
        let due = now.saturating_sub(REPEAT_GRACE_SLOTS * self.pacer.period_ns());
        let target = self.pacer.slot_at(due);
        if target <= out {
            return true;
        }
        let from = (out + 1).max((target + 1).saturating_sub(self.max_catch_up()));
        (from..=target).all(|s| self.emit(s))
    }

    /// Encodes the held frame in `slot`. Returns `false` when the pipeline
    /// must stop.
    fn emit(&mut self, slot: u64) -> bool {
        let pts = i64::try_from(self.pacer.slot_ns(slot)).unwrap_or(i64::MAX);
        let input = match &self.held {
            None => return true,
            Some(Held::Gpu(g)) => match g.new_ref(pts) {
                Ok(g) => Input::Gpu(g),
                Err(e) => {
                    self.flags.drops.fetch_add(1, Ordering::Relaxed);
                    self.err_log
                        .log(|n| log::warn!("video: frame skipped: {e} (+{n} more)"));
                    return true;
                }
            },
            Some(Held::Cpu(f)) => match to_video_frame(f, &mut self.scratch) {
                Ok(mut v) => {
                    v.pts_ns = pts;
                    let owner = match &f.data {
                        FrameData::Shm { bytes, .. } => Some(Arc::clone(bytes)),
                        FrameData::DmaBuf { .. } => None,
                    };
                    Input::Cpu(v, owner)
                }
                Err(e) => {
                    self.flags.drops.fetch_add(1, Ordering::Relaxed);
                    self.err_log
                        .log(|n| log::warn!("video: frame skipped: {e:?} (+{n} more)"));
                    self.held = None;
                    return true;
                }
            },
        };
        self.out_slot = Some(slot);
        match self.sink.encode(input) {
            Encoded::Done => true,
            Encoded::GpuRejected => {
                // The encoder cannot take the imported frames. The capture
                // goes back to SHM.
                self.importer = None;
                self.held = None;
                if let Some(c) = self.capture {
                    lock(c).report_dmabuf_failure(None);
                }
                true
            }
            Encoded::Fatal => {
                self.flags.failed.store(true, Ordering::Relaxed);
                false
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn video_loop(
    rx: &FrameRx<CapturedFrame>,
    candidates: &[revry_encode::Candidate],
    fps: u32,
    max_resolution: Option<(u32, u32)>,
    importer: Option<Importer>,
    handle: &BufferHandle,
    flags: &Flags,
    capture: Option<&Mutex<CaptureSource>>,
) {
    let mut vl = VideoLoop {
        sink: VideoSink {
            candidates,
            fps,
            max_resolution,
            encoder: None,
            handle,
            err_log: RateLog::new(Duration::from_secs(5)),
        },
        importer,
        flags,
        capture,
        pacer: FramePacer::new(fps),
        held: None,
        out_slot: None,
        clock: None,
        scratch: Vec::new(),
        import_streak: 0,
        err_log: RateLog::new(Duration::from_secs(5)),
    };
    let mut last_trim = Instant::now();
    while !flags.stop.load(Ordering::Relaxed) {
        if last_trim.elapsed() >= TRIM_PERIOD {
            trim_heap();
            last_trim = Instant::now();
        }
        match rx.recv_timeout(vl.wait()) {
            Ok(f) => {
                if !vl.on_frame(f) {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                if !flags.stop.load(Ordering::Relaxed) {
                    let cause = capture.and_then(|c| lock(c).take_error());
                    if matches!(cause, Some(CaptureError::ShareEnded)) {
                        flags.share_ended.store(true, Ordering::Relaxed);
                    }
                    let cause =
                        cause.map_or_else(|| "source closed".to_string(), |e| e.to_string());
                    log::error!("video: capture stopped: {cause}");
                    flags.failed.store(true, Ordering::Relaxed);
                }
                return;
            }
        }
        if !vl.repeat_due() {
            return;
        }
    }
}

/// An audio capture that ran this long counts as good: the retry delay
/// starts over.
const AUDIO_PROVEN: Duration = Duration::from_secs(10);
/// How often the audio thread looks at the stop flag and the capture.
const AUDIO_POLL: Duration = Duration::from_millis(100);
/// How often the audio thread checks the focused app.
const FOCUS_POLL: Duration = Duration::from_millis(500);

/// Runs the PipeWire audio capture until the pipeline stops. A failed
/// start (PipeWire is not up yet at login) or a capture that stops by
/// itself starts again after the [`Backoff`] delay. Until then the tracks
/// stay silent.
fn audio_capture(
    routing: &RoutingRules,
    allowlist_apps: &[String],
    chunks: &SyncSender<AudioChunk>,
    flags: &Flags,
) {
    let stopped = || flags.stop.load(Ordering::Relaxed);
    let mut backoff = Backoff::default();
    let mut focus = crate::focus::FocusTracker::new(allowlist_apps.to_vec());
    while !stopped() {
        if backoff.ready(Instant::now()) {
            match AudioCapture::start(routing.clone(), chunks.clone()) {
                Ok(capture) => {
                    let started = Instant::now();
                    let _ = focus.poll();
                    if let Some(app) = focus.current() {
                        capture.set_focus(Some(app));
                    }
                    let mut last_focus = Instant::now();
                    while !stopped() && capture.is_running() {
                        if last_focus.elapsed() >= FOCUS_POLL {
                            last_focus = Instant::now();
                            if let Some(app) = focus.poll() {
                                capture.set_focus(app);
                            }
                        }
                        std::thread::sleep(AUDIO_POLL);
                    }
                    if stopped() {
                        capture.stop();
                        return;
                    }
                    if started.elapsed() >= AUDIO_PROVEN {
                        backoff.reset();
                    }
                    let delay = backoff.fail(Instant::now());
                    log::warn!("audio capture stopped; next try in {} s", delay.as_secs());
                }
                Err(e) => {
                    let delay = backoff.fail(Instant::now());
                    log::warn!(
                        "audio capture: {e}; audio tracks stay silent; next try in {} s",
                        delay.as_secs()
                    );
                }
            }
        }
        std::thread::sleep(AUDIO_POLL);
    }
}

/// Silent blocks in a row before a track reuses its last silent packet.
/// In this time the Opus encoder state settles on silence (the encoder
/// looks 6.5 ms ahead), so all later silent packets are the same.
const SILENCE_SETTLE_BLOCKS: u32 = 5;

/// One audio track and its encoder.
struct AudioTrack {
    track: Track,
    enc: AudioEncoder,
    /// Silent blocks in a row.
    silent_run: u32,
    /// A packet of the settled encoder for a silent block, and its
    /// `pts` minus the block time (µs). A silent block reuses it with no
    /// encode: a track with no sound costs almost no CPU.
    silence: Option<(EncodedPacket, i64)>,
}

impl AudioTrack {
    fn encode(&mut self, pts_ns: i64, samples: &[f32]) -> Result<Vec<EncodedPacket>, String> {
        let block_us = pts_ns / 1000;
        if !samples.iter().all(|s| *s == 0.0) {
            self.silent_run = 0;
            return self.enc.encode(pts_ns, samples).map_err(|e| e.to_string());
        }
        self.silent_run = self.silent_run.saturating_add(1);
        if self.silent_run > SILENCE_SETTLE_BLOCKS
            && let Some((p, offset)) = &self.silence
        {
            let pts = block_us + offset;
            return Ok(vec![EncodedPacket {
                pts,
                dts: pts + (p.dts - p.pts),
                ..p.clone()
            }]);
        }
        let packets = self
            .enc
            .encode(pts_ns, samples)
            .map_err(|e| e.to_string())?;
        if self.silent_run >= SILENCE_SETTLE_BLOCKS
            && self.silence.is_none()
            && let [p] = packets.as_slice()
        {
            self.silence = Some((p.clone(), p.pts - block_us));
        }
        Ok(packets)
    }
}

fn audio_loop(
    rx: &Receiver<AudioChunk>,
    tracks: &[Track],
    encoders: Vec<(Track, AudioEncoder)>,
    handle: &BufferHandle,
    flags: &Flags,
) {
    let mut mixer = Mixer::new(tracks, revry_audio::monotonic_ns(), MIX_LATENCY_NS);
    let mut outs: Vec<AudioTrack> = encoders
        .into_iter()
        .map(|(track, enc)| AudioTrack {
            track,
            enc,
            silent_run: 0,
            silence: None,
        })
        .collect();
    let mut err_log = RateLog::new(Duration::from_secs(5));
    while !flags.stop.load(Ordering::Relaxed) {
        // Sleep until the next block is ready, then take all chunks that
        // came. One wake-up for each block, not one for each chunk. The
        // channel holds more chunks than come in one block time. Without a
        // source, the tracks stay silent but continuous.
        let wait = mixer.next_ready_ns() - revry_audio::monotonic_ns();
        std::thread::sleep(Duration::from_nanos(wait.clamp(0, 200_000_000) as u64));
        while let Ok(c) = rx.try_recv() {
            mixer.push(c.node_id, c.track, c.pts_ns, &c.samples);
        }
        for block in mixer.pop_ready(revry_audio::monotonic_ns()) {
            let Some(out) = outs.iter_mut().find(|t| t.track == block.track) else {
                continue;
            };
            match out.encode(block.pts_ns, &block.samples) {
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
        for pair in row.as_chunks_mut::<2>().0 {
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
                bytes: Arc::new(bytes),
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
    fn a_thread_that_ends_before_the_stop_fails_the_pipeline() {
        let flags = Arc::new(Flags::default());
        // A panic: the guard drops while the thread unwinds.
        let t = spawn_guarded("test-panic", &flags, || panic!("boom")).unwrap();
        assert!(t.join().is_err());
        assert!(flags.failed.load(Ordering::Relaxed));

        let flags = Arc::new(Flags::default());
        let t = spawn_guarded("test-return", &flags, || {}).unwrap();
        t.join().unwrap();
        assert!(flags.failed.load(Ordering::Relaxed));

        // After the stop, an end is not a failure.
        let flags = Arc::new(Flags::default());
        flags.stop.store(true, Ordering::Relaxed);
        spawn_guarded("test-stop", &flags, || {})
            .unwrap()
            .join()
            .unwrap();
        assert!(!flags.failed.load(Ordering::Relaxed));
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

    #[test]
    fn start_error_treats_no_stream_as_cancelled() {
        assert!(matches!(
            StartError::from(CaptureError::NoStream),
            StartError::Cancelled(_)
        ));
        assert!(matches!(
            StartError::from(CaptureError::Portal("Portal request was cancelled".into())),
            StartError::Cancelled(_)
        ));
        assert!(matches!(
            StartError::from(CaptureError::Portal("other portal error".into())),
            StartError::Failed(_)
        ));
    }
}
