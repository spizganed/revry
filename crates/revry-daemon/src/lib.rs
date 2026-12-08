//! Revry daemon: the pipeline owner, the IPC server, the capture-mode
//! controller, hotkeys, the tray and the save cue.

pub mod allowlist;
pub mod backoff;
pub mod convert;
pub mod cue;
pub mod hotkey;
pub mod logger;
pub mod monitor;
pub mod pipeline;
pub mod tray;

use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use revry_audio::RoutingRules;
use revry_core::ipc::{self, Request, Response, StatusInfo};
use revry_core::{CaptureMode, Config, ContainerKind, GpuProfile, ProfileSet};
use revry_encode::shrink::{ShrinkOptions, ShrinkTarget};
use revry_encode::{BackendPreference, Container, DEFAULT_AUDIO_BITRATE, Snapshot, StreamParams};

use backoff::Backoff;
use pipeline::{BufferHandle, Pipeline, PipelineSpec, Source, StartError, SyntheticVideo};

/// How often the allowlist watcher reads `/proc`.
pub const ALLOWLIST_POLL: Duration = Duration::from_secs(2);
/// How often a blocked pipeline start looks at the stop flag and the state.
const START_POLL: Duration = Duration::from_millis(100);
/// How often a Shrink job looks at the stop flag and the client.
const JOB_POLL: Duration = Duration::from_millis(100);
/// Shutdown waits this long for Shrink jobs to clean up.
const JOB_WAIT: Duration = Duration::from_secs(30);
/// A new pipeline must hold this many seconds (at most) before the start
/// counts as good. A shorter run that fails keeps the backoff growing.
const PROVEN_MAX_SECONDS: u32 = 10;

/// Daemon start options.
#[derive(Debug, Clone)]
pub struct Options {
    pub config: Config,
    /// Use the synthetic source and libx264 (development).
    pub synthetic: Option<SyntheticVideo>,
    /// Override of `config.buffer_seconds` and the profile value.
    pub buffer_seconds: Option<u32>,
    /// Start the tray and the hotkey backends.
    pub desktop: bool,
}

/// The development profile: H.264, 1 s GOP, no B-frames.
pub fn dev_profile(fps: u32) -> GpuProfile {
    GpuProfile::from_toml(&format!(
        r#"
        [architecture]
        vendor = "nvidia"
        generation = "dev"
        [recommended]
        codec = "h264"
        rate_control = "cqp"
        cqp_value = 28
        b_frames = 0
        keyframe_interval_sec = 1
        max_resolution = "1080p"
        fps = {fps}
        buffer_seconds = 30
        buffer_storage = "ram"
        "#
    ))
    .expect("dev profile parses")
}

/// Build the pipeline spec from the options. Errors say why no pipeline
/// can run (for example no supported GPU).
pub fn pipeline_spec(opts: &Options) -> Result<PipelineSpec, String> {
    let (profile, preference, source) = match opts.synthetic {
        Some(v) => (
            dev_profile(v.fps),
            BackendPreference::Software,
            Source::Synthetic(v),
        ),
        None => {
            let set = ProfileSet::builtin();
            let gpus = revry_core::gpu::probe_drm(Path::new("/sys/class/drm"));
            let p = revry_core::gpu::resolve_profile(&set, &gpus, opts.config.profile.as_deref())
                .ok_or_else(|| {
                format!(
                    "no GPU profile for {:?} (set `profile` in {})",
                    gpus.iter().map(|g| g.pci_id()).collect::<Vec<_>>(),
                    revry_core::config::config_path().display()
                )
            })?;
            log::info!("profile: {}", p.architecture.generation);
            (p.clone(), BackendPreference::Auto, Source::Capture)
        }
    };
    let buffer_seconds = opts
        .buffer_seconds
        .or(opts.config.buffer_seconds)
        .unwrap_or(profile.recommended.buffer_seconds)
        .max(1);
    let routing = RoutingRules {
        split: opts.config.audio_split,
        ..RoutingRules::default()
    };
    Ok(PipelineSpec {
        profile,
        preference,
        buffer_seconds,
        routing,
        audio_bitrate: DEFAULT_AUDIO_BITRATE,
        source,
        monitor: match &opts.config.capture {
            CaptureMode::Desktop { monitor } => monitor::parse_index(monitor),
            _ => None,
        },
    })
}

#[derive(Default)]
struct Inner {
    /// The user paused the buffer.
    paused: bool,
    /// The capture mode wants the pipeline (allowlist: an app runs).
    wanted: bool,
    pipeline: Option<Pipeline>,
    /// The buffer of the last stopped pipeline. A clip uses it while the
    /// live buffer is empty (paused, restart) and it is not too old. It is
    /// set before the old pipeline stops and cleared when the new buffer
    /// is proven (see [`Inner::settle`]).
    retained: Option<Retained>,
    /// Drops of stopped pipelines.
    old_drops: u64,
    /// Delay between failed starts. Resets when a new pipeline is proven.
    backoff: Backoff,
    /// The user cancelled the portal dialog. No start until the user
    /// resumes, so the dialog does not come back by itself.
    halted: bool,
}

/// A kept buffer and the time it was kept.
struct Retained {
    handle: BufferHandle,
    at: Instant,
}

impl Inner {
    /// Keep `h` for clips if it has content. A fresh kept buffer that is
    /// longer than `h` stays: a short failed run must not replace it.
    fn retain(&mut self, h: &BufferHandle, now: Instant, max_age: Duration) {
        if !h.has_output() {
            return;
        }
        let keep_old = self
            .fresh_retained(now, max_age)
            .is_some_and(|old| old.seconds() > h.seconds());
        if !keep_old {
            self.retained = Some(Retained {
                handle: h.clone(),
                at: now,
            });
        }
    }

    /// The kept buffer, if its newest packet is not older than `max_age`.
    /// The newest packet is from the time it was kept.
    fn fresh_retained(&self, now: Instant, max_age: Duration) -> Option<&BufferHandle> {
        self.retained
            .as_ref()
            .filter(|r| now.saturating_duration_since(r.at) <= max_age)
            .map(|r| &r.handle)
    }

    /// Call at each reconcile. When the live buffer holds `proven_seconds`
    /// or more, the start is good: reset the backoff and drop the kept
    /// buffer. A pipeline with fewer seconds changes nothing.
    fn settle(&mut self, proven_seconds: u32) {
        let live = self.pipeline.as_ref().map(|p| p.handle().seconds());
        self.settle_live(live, proven_seconds);
    }

    fn settle_live(&mut self, live_seconds: Option<u32>, proven_seconds: u32) {
        if live_seconds.is_some_and(|s| s >= proven_seconds) {
            self.backoff.reset();
            self.retained = None;
        }
    }
}

/// The snapshot of the live buffer, or of the retained one when the live
/// buffer is empty.
fn first_snapshot(
    live: Option<&BufferHandle>,
    retained: Option<&BufferHandle>,
) -> Option<(Snapshot, Vec<StreamParams>)> {
    live.and_then(BufferHandle::snapshot)
        .or_else(|| retained.and_then(BufferHandle::snapshot))
}

/// The daemon. Share it as `Arc<Daemon>`.
pub struct Daemon {
    config: Config,
    save_dir: PathBuf,
    spec: Result<PipelineSpec, String>,
    inner: Mutex<Inner>,
    /// Serializes pipeline starts and stops. A start can take long (the
    /// portal dialog), so `inner` is not held for it.
    control: Mutex<()>,
    stop: Arc<AtomicBool>,
    /// Number of running Shrink jobs. Shutdown waits for 0.
    jobs: Mutex<usize>,
    jobs_done: Condvar,
}

/// A running Shrink job. The drop ends it and wakes shutdown.
struct JobGuard<'a>(&'a Daemon);

impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        *lock(&self.0.jobs) -= 1;
        self.0.jobs_done.notify_all();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Daemon {
    pub fn new(opts: &Options, stop: Arc<AtomicBool>) -> Arc<Self> {
        let spec = pipeline_spec(opts);
        if let Err(e) = &spec {
            log::error!("pipeline: {e}");
        }
        let inner = Inner {
            paused: matches!(opts.config.capture, CaptureMode::Manual),
            wanted: !matches!(opts.config.capture, CaptureMode::Allowlist { .. }),
            ..Inner::default()
        };
        Arc::new(Self {
            save_dir: opts.config.resolved_save_dir(),
            config: opts.config.clone(),
            spec,
            inner: Mutex::new(inner),
            control: Mutex::new(()),
            stop,
            jobs: Mutex::new(0),
            jobs_done: Condvar::new(),
        })
    }

    pub fn stop_flag(&self) -> &Arc<AtomicBool> {
        &self.stop
    }

    /// Ask the daemon to exit.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn save_dir(&self) -> &Path {
        &self.save_dir
    }

    /// True when the state wants a running pipeline.
    fn should_run(&self) -> bool {
        let g = lock(&self.inner);
        !g.paused && g.wanted && !g.halted && !self.stop.load(Ordering::Relaxed)
    }

    /// The age limit of a kept buffer: the buffer length.
    fn max_age(&self) -> Duration {
        self.spec.as_ref().map_or(Duration::ZERO, |s| {
            Duration::from_secs(u64::from(s.buffer_seconds))
        })
    }

    /// Run `Pipeline::start` on a helper thread and wait for it. Returns
    /// `None` if the stop flag came first, or the state no longer wants a
    /// pipeline (pause, halt, allowlist app gone). The helper then ends
    /// alone and drops its pipeline, so neither exit nor a pause waits for
    /// the portal dialog.
    fn start_pipeline(&self, spec: &PipelineSpec) -> Option<Result<Pipeline, StartError>> {
        let (tx, rx) = mpsc::channel();
        let spec = spec.clone();
        let helper = std::thread::Builder::new()
            .name("revry-start".into())
            .spawn(move || {
                let _ = tx.send(Pipeline::start(&spec));
            });
        if let Err(e) = helper {
            return Some(Err(StartError::Failed(format!("start thread: {e}"))));
        }
        loop {
            match rx.recv_timeout(START_POLL) {
                Ok(r) => return Some(r),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !self.should_run() {
                        return None;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Some(Err(StartError::Failed("start thread ended".into())));
                }
            }
        }
    }

    /// Start or stop the pipeline to match the state.
    pub fn reconcile(&self) {
        let _control = lock(&self.control);
        let mut g = lock(&self.inner);
        // The start counts as good only after some seconds of content.
        let proven = self.spec.as_ref().map_or(PROVEN_MAX_SECONDS, |s| {
            s.buffer_seconds.min(PROVEN_MAX_SECONDS)
        });
        g.settle(proven);
        if g.pipeline.as_ref().is_some_and(Pipeline::failed) {
            let p = g.pipeline.take().expect("pipeline");
            g.old_drops += p.drops();
            // Set before the stop (it joins threads), so clips keep working.
            g.retain(p.handle(), Instant::now(), self.max_age());
            let delay = g.backoff.fail(Instant::now());
            log::warn!("buffer: pipeline failed; next try in {} s", delay.as_secs());
            drop(g);
            drop(p.stop());
            g = lock(&self.inner);
        }
        let should_run = !g.paused && g.wanted && !g.halted && !self.stop.load(Ordering::Relaxed);
        match (&g.pipeline, should_run) {
            (None, true) => {
                let Ok(spec) = &self.spec else {
                    return;
                };
                if !g.backoff.ready(Instant::now()) {
                    return;
                }
                drop(g);
                let Some(started) = self.start_pipeline(spec) else {
                    return;
                };
                let mut g = lock(&self.inner);
                match started {
                    Ok(p) => {
                        log::info!("buffer: started ({} s)", spec.buffer_seconds);
                        g.pipeline = Some(p);
                    }
                    Err(StartError::Cancelled(e)) => {
                        log::warn!("buffer: {e}; resume the buffer to ask again");
                        g.halted = true;
                    }
                    Err(StartError::Failed(e)) => {
                        let delay = g.backoff.fail(Instant::now());
                        log::error!(
                            "buffer: cannot start: {e}; next try in {} s",
                            delay.as_secs()
                        );
                    }
                }
            }
            (Some(_), false) => {
                let p = g.pipeline.take().expect("pipeline");
                g.old_drops += p.drops();
                g.retain(p.handle(), Instant::now(), self.max_age());
                drop(g);
                drop(p.stop());
                log::info!("buffer: stopped");
            }
            _ => {}
        }
    }

    /// Set the allowlist state.
    pub fn set_wanted(&self, wanted: bool) {
        let changed = {
            let mut g = lock(&self.inner);
            std::mem::replace(&mut g.wanted, wanted) != wanted
        };
        if changed {
            log::info!(
                "allowlist: {}",
                if wanted { "app runs" } else { "no app runs" }
            );
            self.reconcile();
        }
    }

    pub fn set_paused(&self, paused: bool) {
        {
            let mut g = lock(&self.inner);
            g.paused = paused;
            if !paused {
                // A user resume tries at once, also after a cancelled dialog.
                g.backoff.reset();
                g.halted = false;
            }
        }
        self.reconcile();
    }

    pub fn status(&self) -> StatusInfo {
        let g = lock(&self.inner);
        StatusInfo {
            buffering: g.pipeline.is_some(),
            paused: g.paused,
            halted: g.halted,
            buffer_seconds: g.pipeline.as_ref().map_or(0, |p| p.handle().seconds()),
            retained_seconds: g
                .fresh_retained(Instant::now(), self.max_age())
                .map_or(0, BufferHandle::seconds),
            drops: g.old_drops + g.pipeline.as_ref().map_or(0, Pipeline::drops),
        }
    }

    /// Save the buffer to a new file in a worker thread and wait for it.
    /// Then play the save cue (in the background).
    pub fn clip(&self) -> Result<PathBuf, String> {
        let (live, retained) = {
            let g = lock(&self.inner);
            (
                g.pipeline.as_ref().map(|p| p.handle().clone()),
                g.fresh_retained(Instant::now(), self.max_age()).cloned(),
            )
        };
        let (snap, streams) =
            first_snapshot(live.as_ref(), retained.as_ref()).ok_or("the replay buffer is empty")?;
        let dir = self.save_dir.clone();
        let container = self.config.container;
        let worker = std::thread::Builder::new()
            .name("revry-save".into())
            .spawn(move || -> Result<PathBuf, String> {
                std::fs::create_dir_all(&dir)
                    .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
                let path = revry_core::config::reserve_clip_path(&dir, container)
                    .map_err(|e| format!("cannot create a clip in {}: {e}", dir.display()))?;
                let c = match container {
                    ContainerKind::Mkv => Container::Mkv,
                    ContainerKind::Mp4 => Container::Mp4,
                };
                revry_encode::save(&snap, &streams, &path, c).map_err(|e| {
                    let _ = std::fs::remove_file(&path);
                    format!("save failed: {e}")
                })?;
                Ok(path)
            })
            .map_err(|e| format!("save thread: {e}"))?;
        let path = worker.join().map_err(|_| "save thread panicked")??;
        log::info!("clip: {}", path.display());
        self.cue(&path);
        Ok(path)
    }

    /// Shrink `input` to at most `target_mb` MB. The output goes next to
    /// the input. The job cancels when the daemon stops or `gone` says the
    /// client left. A failed or cancelled job leaves no output file.
    pub fn shrink(
        &self,
        input: &Path,
        target_mb: u32,
        gone: &dyn Fn() -> bool,
    ) -> Result<PathBuf, String> {
        if target_mb == 0 {
            return Err("the target size must be at least 1 MB".into());
        }
        if !input.is_file() {
            return Err(format!("{} is not a file", input.display()));
        }
        let spec = self.spec.as_ref().map_err(Clone::clone)?;
        let _job = self.begin_job().ok_or("the daemon is stopping")?;
        let output = reserve_shrunk_path(input, target_mb)
            .map_err(|e| format!("cannot create the output file: {e}"))?;
        let mut opts = ShrinkOptions::new(
            spec.profile.clone(),
            ShrinkTarget::SizeMb(f64::from(target_mb)),
        );
        opts.backend = spec.preference;
        let cancel = AtomicBool::new(false);
        let result = std::thread::scope(|scope| {
            let job = scope.spawn(|| {
                revry_encode::shrink::shrink(input, &output, &opts, &mut |_| {}, &cancel)
            });
            while !job.is_finished() {
                if self.stop.load(Ordering::Relaxed) || gone() {
                    cancel.store(true, Ordering::Relaxed);
                }
                std::thread::sleep(JOB_POLL);
            }
            job.join()
        });
        let report = match result {
            Ok(Ok(report)) => report,
            Ok(Err(e)) => {
                // `reserve_shrunk_path` made the file. No result: remove it.
                let _ = std::fs::remove_file(&output);
                return Err(format!("shrink failed: {e}"));
            }
            Err(_) => {
                let _ = std::fs::remove_file(&output);
                return Err("shrink thread panicked".into());
            }
        };
        log::info!(
            "shrink: {} ({} bytes, {})",
            output.display(),
            report.output_bytes,
            report.encoder
        );
        Ok(output)
    }

    /// Count a new Shrink job. `None` when the daemon is stopping, so
    /// shutdown never misses a job.
    fn begin_job(&self) -> Option<JobGuard<'_>> {
        let mut n = lock(&self.jobs);
        if self.stop.load(Ordering::Relaxed) {
            return None;
        }
        *n += 1;
        Some(JobGuard(self))
    }

    /// Wait until no Shrink job runs, at most [`JOB_WAIT`]. The jobs
    /// already see the stop flag and remove their files.
    fn wait_jobs(&self) {
        let n = lock(&self.jobs);
        let (n, timeout) = self
            .jobs_done
            .wait_timeout_while(n, JOB_WAIT, |n| *n > 0)
            .unwrap_or_else(|e| e.into_inner());
        if timeout.timed_out() {
            log::warn!("shutdown: {} shrink job(s) did not end", *n);
        }
    }

    fn cue(&self, path: &Path) {
        let (chime, notify) = (self.config.save_cue, self.config.notify);
        if !chime && !notify {
            return;
        }
        let path = path.to_path_buf();
        let _ = std::thread::Builder::new()
            .name("revry-cue".into())
            .spawn(move || {
                if notify {
                    cue::notify_saved(&path);
                }
                if chime {
                    cue::play_chime();
                }
            });
    }

    /// Stop the pipeline for exit. Wait for the Shrink jobs to clean up.
    pub fn shutdown(&self) {
        self.request_stop();
        self.reconcile();
        self.wait_jobs();
    }

    /// Apply one request.
    pub fn handle_request(&self, req: &Request) -> Response {
        self.handle_request_from(req, &|| false)
    }

    /// Apply one request. `gone` tells if the client left. It cancels a
    /// running Shrink job.
    pub fn handle_request_from(&self, req: &Request, gone: &dyn Fn() -> bool) -> Response {
        match req {
            Request::Clip => match self.clip() {
                Ok(p) => Response::Clip(p),
                Err(e) => Response::Error(e),
            },
            Request::Status => Response::Status(self.status()),
            Request::Pause => {
                self.set_paused(true);
                Response::Ok
            }
            Request::Resume => {
                self.set_paused(false);
                Response::Ok
            }
            Request::Shutdown => {
                self.request_stop();
                Response::Ok
            }
            Request::Shrink { input, target_mb } => match self.shrink(input, *target_mb, gone) {
                Ok(p) => Response::Shrunk(p),
                Err(e) => Response::Error(e),
            },
        }
    }
}

/// Reserve `<stem>_<N>mb.mp4` beside `input` (`_2`, `_3`, ... if taken).
fn reserve_shrunk_path(input: &Path, target_mb: u32) -> io::Result<PathBuf> {
    let stem = input
        .file_stem()
        .map_or_else(|| "clip".into(), |s| s.to_string_lossy().into_owned());
    let dir = input.parent().unwrap_or_else(|| Path::new("."));
    for n in 1u32.. {
        let suffix = if n == 1 {
            String::new()
        } else {
            format!("_{n}")
        };
        let path = dir.join(format!("{stem}_{target_mb}mb{suffix}.mp4"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("the suffix loop only ends with a return")
}

/// Run the mode controller until stop: reconcile every 500 ms and read
/// `/proc` every [`ALLOWLIST_POLL`] in allowlist mode.
pub fn spawn_controller(daemon: &Arc<Daemon>) -> io::Result<std::thread::JoinHandle<()>> {
    let d = Arc::clone(daemon);
    std::thread::Builder::new()
        .name("revry-control".into())
        .spawn(move || {
            let apps = match &d.config.capture {
                CaptureMode::Allowlist { apps } => Some(apps.clone()),
                _ => None,
            };
            let mut last_poll: Option<Instant> = None;
            while !d.stop.load(Ordering::Relaxed) {
                if let Some(apps) = &apps
                    && last_poll.is_none_or(|t| t.elapsed() >= ALLOWLIST_POLL)
                {
                    last_poll = Some(Instant::now());
                    let names = allowlist::process_names(Path::new("/proc"));
                    d.set_wanted(allowlist::any_running(
                        apps,
                        names.iter().map(String::as_str),
                    ));
                }
                d.reconcile();
                std::thread::sleep(Duration::from_millis(500));
            }
        })
}

/// Bind the socket at `path`. Remove a stale socket file first.
/// Fail if a daemon answers on the path.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    ipc::prepare_socket_dir(path)?;
    if path.exists() {
        match UnixStream::connect(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("a daemon already runs on {}", path.display()),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                std::fs::remove_file(path)?;
            }
            Err(e) => return Err(e),
        }
    }
    UnixListener::bind(path)
}

/// Accept clients until the stop flag is set. One thread serves each client.
pub fn serve(listener: &UnixListener, daemon: &Arc<Daemon>) {
    if let Err(e) = listener.set_nonblocking(true) {
        log::error!("set_nonblocking: {e}");
        return;
    }
    while !daemon.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let d = Arc::clone(daemon);
                std::thread::spawn(move || {
                    if let Err(e) = handle_client(stream, &d) {
                        log::warn!("client error: {e}");
                    }
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => log::warn!("accept: {e}"),
        }
    }
}

/// True when the peer closed the socket. A client waits for the answer and
/// sends nothing, so a readable socket with 0 bytes means it left.
fn client_gone(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut byte = 0u8;
    // SAFETY: `byte` is valid for 1 byte and the fd lives as long as
    // `stream`. MSG_PEEK keeps the data, MSG_DONTWAIT never blocks.
    let n = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            std::ptr::from_mut(&mut byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    n == 0
}

fn handle_client(mut stream: UnixStream, daemon: &Daemon) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    loop {
        let req: Request = match ipc::read_frame(&mut stream) {
            Ok(req) => req,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => {
                let _ = ipc::write_frame(&mut stream, &Response::Error(e.to_string()));
                return Err(e);
            }
        };
        let resp = daemon.handle_request_from(&req, &|| client_gone(&stream));
        ipc::write_frame(&mut stream, &resp)?;
    }
}

/// Run the daemon on `listener` until the stop flag is set: the
/// controller, the desktop parts (tray, hotkeys) when asked, the IPC
/// server. Stops the pipeline before it returns.
pub fn run(listener: &UnixListener, daemon: &Arc<Daemon>, desktop: bool) {
    let controller = match spawn_controller(daemon) {
        Ok(t) => Some(t),
        Err(e) => {
            log::error!("controller thread: {e}");
            None
        }
    };
    if desktop {
        let d = Arc::clone(daemon);
        let trigger: hotkey::Trigger = Arc::new(move || {
            let d = Arc::clone(&d);
            // Save off the hotkey thread so the next press is not lost.
            let _ = std::thread::Builder::new()
                .name("revry-hotkey-clip".into())
                .spawn(move || {
                    if let Err(e) = d.clip() {
                        log::warn!("hotkey clip: {e}");
                    }
                });
        });
        hotkey::start(
            &daemon.config.hotkey.save_clip,
            daemon.config.hotkey.evdev,
            trigger,
        );
        tray::spawn(daemon);
    }
    serve(listener, daemon);
    if let Some(t) = controller {
        let _ = t.join();
    }
    daemon.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;
    use revry_encode::{EncodedPacket, ReplayBuffer};

    fn handle(packets: usize) -> BufferHandle {
        let buffer = Arc::new(ReplayBuffer::new(10, 0));
        for i in 0..packets {
            buffer.push(EncodedPacket {
                stream_index: 0,
                data: Arc::from(vec![0u8; 4]),
                pts: i as i64 * 33_000,
                dts: i as i64 * 33_000,
                duration: 33_000,
                keyframe: true,
            });
        }
        BufferHandle::new(buffer, Vec::new())
    }

    #[test]
    fn empty_live_buffer_falls_back_to_retained() {
        let (live, old) = (handle(0), handle(3));
        let (snap, _) = first_snapshot(Some(&live), Some(&old)).expect("retained is used");
        assert_eq!(snap.packets.len(), 3);
        assert!(first_snapshot(Some(&live), None).is_none());
        assert!(first_snapshot(None, None).is_none());
    }

    #[test]
    fn live_buffer_wins_over_retained() {
        let (live, old) = (handle(2), handle(3));
        let (snap, _) = first_snapshot(Some(&live), Some(&old)).unwrap();
        assert_eq!(snap.packets.len(), 2);
    }

    #[test]
    fn retain_skips_an_empty_buffer() {
        let (mut inner, now) = (Inner::default(), Instant::now());
        inner.retain(&handle(3), now, AGE);
        inner.retain(&handle(0), now, AGE);
        assert!(inner.retained.is_some_and(|r| r.handle.has_output()));
    }

    const AGE: Duration = Duration::from_secs(30);

    /// A buffer of `secs` seconds (one packet each second).
    fn handle_secs(secs: usize) -> BufferHandle {
        let buffer = Arc::new(ReplayBuffer::new(10, 0));
        for i in 0..secs {
            buffer.push(EncodedPacket {
                stream_index: 0,
                data: Arc::from(vec![0u8; 4]),
                pts: i as i64 * 1_000_000,
                dts: i as i64 * 1_000_000,
                duration: 1_000_000,
                keyframe: true,
            });
        }
        BufferHandle::new(buffer, Vec::new())
    }

    #[test]
    fn short_run_does_not_replace_a_longer_retained_buffer() {
        let (mut inner, now) = (Inner::default(), Instant::now());
        inner.retain(&handle_secs(8), now, AGE);
        inner.retain(&handle_secs(1), now, AGE);
        assert_eq!(inner.retained.as_ref().unwrap().handle.seconds(), 8);
        inner.retain(&handle_secs(9), now, AGE);
        assert_eq!(inner.retained.as_ref().unwrap().handle.seconds(), 9);
    }

    #[test]
    fn stale_retained_is_replaced_and_not_served() {
        let (mut inner, t0) = (Inner::default(), Instant::now());
        inner.retain(&handle_secs(8), t0, AGE);
        assert!(inner.fresh_retained(t0 + AGE, AGE).is_some());
        let late = t0 + AGE + Duration::from_secs(1);
        assert!(inner.fresh_retained(late, AGE).is_none());
        inner.retain(&handle_secs(1), late, AGE);
        let r = inner.fresh_retained(late, AGE).expect("replaced");
        assert_eq!(r.seconds(), 1);
    }

    #[test]
    fn start_is_good_only_after_the_proven_seconds() {
        let mut inner = Inner::default();
        inner.retain(&handle_secs(8), Instant::now(), AGE);
        let t = Instant::now();
        inner.backoff.fail(t);
        // One packet (0 s) or too few seconds: backoff and buffer stay.
        inner.settle_live(Some(0), 5);
        inner.settle_live(Some(4), 5);
        inner.settle_live(None, 5);
        assert!(inner.retained.is_some());
        assert!(!inner.backoff.ready(t));
        inner.settle_live(Some(5), 5);
        assert!(inner.retained.is_none());
        assert!(inner.backoff.ready(t));
    }

    fn test_daemon(stop: Arc<AtomicBool>) -> Arc<Daemon> {
        let opts = Options {
            config: Config::default(),
            synthetic: Some(SyntheticVideo::default()),
            buffer_seconds: Some(5),
            desktop: false,
        };
        Daemon::new(&opts, stop)
    }

    #[test]
    fn failed_shrink_leaves_no_output_file() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("bad.mkv");
        std::fs::write(&input, b"not a video").unwrap();
        let d = test_daemon(Arc::new(AtomicBool::new(false)));
        assert!(d.shrink(&input, 10, &|| false).is_err());
        let names: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["bad.mkv"]);
        assert_eq!(*lock(&d.jobs), 0);
    }

    #[test]
    fn no_new_job_after_stop_and_shutdown_waits_for_jobs() {
        let d = test_daemon(Arc::new(AtomicBool::new(false)));
        let job = d.begin_job().expect("job");
        d.request_stop();
        assert!(d.begin_job().is_none());
        let d2 = Arc::clone(&d);
        let waiter = std::thread::spawn(move || d2.wait_jobs());
        std::thread::sleep(Duration::from_millis(200));
        assert!(!waiter.is_finished());
        drop(job);
        waiter.join().unwrap();
    }

    #[test]
    fn shrunk_paths_are_unique() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("a.mkv");
        let a = reserve_shrunk_path(&input, 10).unwrap();
        let b = reserve_shrunk_path(&input, 10).unwrap();
        assert_eq!(a.file_name().unwrap(), "a_10mb.mp4");
        assert_eq!(b.file_name().unwrap(), "a_10mb_2.mp4");
    }
}
