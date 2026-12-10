//! Revry daemon: the pipeline owner, the IPC server, the capture-mode
//! controller, hotkeys, the tray and the save cue.

pub mod allowlist;
pub mod backoff;
pub mod convert;
pub mod cue;
pub mod focus;
pub mod hotkey;
pub mod logger;
pub mod monitor;
pub mod pipeline;
pub mod shrink_job;
pub mod tray;

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use revry_audio::RoutingRules;
use revry_core::ipc::{self, DaemonInfo, HotkeyInfo, Request, Response, StatusInfo};
use revry_core::{CaptureMode, Config, ContainerKind, EncodeOverrides, GpuProfile, ProfileSet};
use revry_encode::{BackendPreference, Container, DEFAULT_AUDIO_BITRATE, Snapshot, StreamParams};

use backoff::Backoff;
use pipeline::{BufferHandle, Cancel, Pipeline, PipelineSpec, Source, StartError, SyntheticVideo};

/// How often the allowlist watcher reads `/proc`.
pub const ALLOWLIST_POLL: Duration = Duration::from_secs(2);
/// How often a blocked pipeline start looks at the stop flag and the state.
const START_POLL: Duration = Duration::from_millis(100);
/// How long the controller sleeps between two reconciles, unless woken.
const CONTROL_PERIOD: Duration = Duration::from_millis(500);
/// A client must send its next request within this time, else the
/// daemon closes the connection.
const CLIENT_IDLE: Duration = Duration::from_secs(30);
/// The longest time that one answer may wait for a client that does not
/// read.
const CLIENT_WRITE: Duration = Duration::from_secs(10);
/// Fallback path for the running binary when no file exists on disk.
pub const SELF_EXE: &str = "/proc/self/exe";

/// Return the on-disk binary path for `exe` (stripping Linux's `" (deleted)"`
/// suffix when that file exists), or [`SELF_EXE`] when no file is on disk.
///
/// Inside an AppImage, `current_exe` points to the mounted `revry-daemon`
/// binary; the `.AppImage` entry point runs the `revry` CLI (see
/// `packaging/linux/Packager.toml`), so `APPIMAGE` is not exec'd directly.
pub fn resolve_exe(exe: Option<&Path>) -> PathBuf {
    if let Some(path) = exe {
        let bytes = path.as_os_str().as_bytes();
        let candidate = match bytes.strip_suffix(b" (deleted)") {
            Some(stripped) => PathBuf::from(OsString::from_vec(stripped.to_vec())),
            None => path.to_path_buf(),
        };
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(SELF_EXE)
}

/// The daemon binary on disk, or [`SELF_EXE`] when missing.
pub fn self_exe() -> PathBuf {
    resolve_exe(std::env::current_exe().ok().as_deref())
}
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
    /// The binary that runs Shrink jobs (see [`shrink_job`]). `None` is the
    /// running executable. A test binary sets the daemon binary here.
    pub job_exe: Option<PathBuf>,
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

/// The profile the recorder uses: the `[encode]` overrides first, then the
/// B-frame clamp. The clamp comes last, so a user value never exceeds the
/// probed limit. `max_bframes` is `None` when there is no probe.
fn finalize_profile(
    mut p: GpuProfile,
    overrides: &EncodeOverrides,
    max_bframes: Option<u32>,
) -> GpuProfile {
    overrides.apply(&mut p.recommended);
    if let Some(max) = max_bframes {
        p.recommended.b_frames = revry_core::effective_b_frames(&p, max);
    }
    p
}

/// Build the pipeline spec from the options, and the `Info` answer without
/// the hotkey. The spec error says why no pipeline can run (for example no
/// supported GPU).
pub fn pipeline_spec(opts: &Options) -> (Result<PipelineSpec, String>, DaemonInfo) {
    let none = EncodeOverrides::default();
    let (profile, info, preference, source) = match opts.synthetic {
        Some(v) => {
            let info = DaemonInfo {
                gpu: None,
                vendor: None,
                recommended: Some(dev_profile(v.fps)),
                active: Some(finalize_profile(
                    dev_profile(v.fps),
                    &opts.config.encode,
                    None,
                )),
                profile_error: None,
                hotkey: HotkeyInfo::default(),
            };
            (
                Ok(info.active.clone().expect("set above")),
                info,
                BackendPreference::Software,
                Source::Synthetic(v),
            )
        }
        None => {
            let set = ProfileSet::builtin();
            let gpus = revry_core::gpu::probe_drm(Path::new("/sys/class/drm"));
            let gpu = revry_core::gpu::pick_gpu(&gpus);
            // The probe opens real encoders: run it once here, before the
            // recording encoder opens. Both profiles below use this result.
            let caps = gpu.and_then(|g| g.vendor()).and_then(revry_encode::probe);
            let max = caps.as_ref().map(|c| c.max_bframes);
            let resolve = |forced: Option<&str>| {
                revry_core::gpu::resolve_profile(&set, &gpus, forced, caps.as_ref()).cloned()
            };
            let active = resolve(opts.config.profile.as_deref())
                .map(|p| finalize_profile(p, &opts.config.encode, max))
                .ok_or_else(|| {
                    format!(
                        "no GPU profile for {:?} (set `profile` in {})",
                        gpus.iter().map(|g| g.pci_id()).collect::<Vec<_>>(),
                        revry_core::config::config_path().display()
                    )
                });
            if let Ok(p) = &active {
                log::info!("profile: {}", p.architecture.generation);
            }
            // Every encoder open (recording and Shrink) takes the profile
            // from the spec.
            let info = DaemonInfo {
                gpu: gpu.map(|g| g.pci_id()),
                vendor: gpu.and_then(|g| g.vendor()),
                recommended: resolve(None).map(|p| finalize_profile(p, &none, max)),
                active: active.as_ref().ok().cloned(),
                profile_error: active.as_ref().err().cloned(),
                hotkey: HotkeyInfo::default(),
            };
            (active, info, BackendPreference::Auto, Source::Capture)
        }
    };
    let spec = profile.map(|profile| {
        let buffer_seconds = opts
            .buffer_seconds
            .or(opts.config.buffer_seconds)
            .unwrap_or(profile.recommended.buffer_seconds)
            .max(1);
        let allowlist_apps = match &opts.config.capture {
            CaptureMode::Allowlist { apps } => apps.clone(),
            _ => Vec::new(),
        };
        let routing = RoutingRules {
            split: opts.config.audio_split,
            game: allowlist_apps
                .iter()
                .map(|a| focus::normalize_app_name(a))
                .filter(|a| !a.is_empty())
                .collect(),
            ..RoutingRules::default()
        };
        PipelineSpec {
            profile,
            preference,
            buffer_seconds,
            routing,
            audio_bitrate: DEFAULT_AUDIO_BITRATE,
            source,
            monitor: match &opts.config.capture {
                CaptureMode::Desktop { monitor } => monitor::parse_select(monitor),
                _ => revry_capture::x11::MonitorSelect::Active,
            },
            allowlist_apps,
        }
    });
    (spec, info)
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
    /// The user cancelled the portal dialog or stopped the screen share.
    /// No start until the user resumes, so the dialog does not come back
    /// by itself.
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

    /// Update the retained timestamp once the pipeline finishes stopping so
    /// thread-join latency does not count against `max_age`.
    fn refresh_retained(&mut self, h: &BufferHandle, now: Instant) {
        if let Some(r) = &mut self.retained
            && Arc::ptr_eq(&r.handle.buffer, &h.buffer)
        {
            r.at = now;
        }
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
    /// The `Info` answer. The hotkey part is in `hotkey`.
    info: DaemonInfo,
    /// Written by the hotkey backends when they bind.
    hotkey: Arc<Mutex<HotkeyInfo>>,
    /// `Restart` was requested: `main` starts the process again.
    restart: AtomicBool,
    inner: Mutex<Inner>,
    /// Serializes pipeline starts and stops. A start can take long (the
    /// portal dialog), so `inner` is not held for it.
    control: Mutex<()>,
    stop: Arc<AtomicBool>,
    /// Set to wake the controller before its next period.
    wake: Mutex<bool>,
    woken: Condvar,
    job_exe: Option<PathBuf>,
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
        let (spec, info) = pipeline_spec(opts);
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
            info,
            hotkey: Arc::new(Mutex::new(HotkeyInfo::default())),
            restart: AtomicBool::new(false),
            inner: Mutex::new(inner),
            control: Mutex::new(()),
            stop,
            wake: Mutex::new(false),
            woken: Condvar::new(),
            job_exe: opts.job_exe.clone(),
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
        self.wake_controller();
    }

    /// Make the controller reconcile now.
    fn wake_controller(&self) {
        *lock(&self.wake) = true;
        self.woken.notify_all();
    }

    /// Sleep until [`CONTROL_PERIOD`] passed or the controller is woken.
    fn wait_for_wake(&self) {
        let g = lock(&self.wake);
        let (mut g, _) = self
            .woken
            .wait_timeout_while(g, CONTROL_PERIOD, |woken| !*woken)
            .unwrap_or_else(|e| e.into_inner());
        *g = false;
    }

    /// True after a `Restart` request. The caller starts the process again
    /// when `run` returns.
    pub fn restart_requested(&self) -> bool {
        self.restart.load(Ordering::Relaxed)
    }

    fn info(&self) -> DaemonInfo {
        DaemonInfo {
            hotkey: lock(&self.hotkey).clone(),
            ..self.info.clone()
        }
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

    /// Start a pipeline (see [`run_start`]). `None`: the state stopped
    /// wanting it before the start ended.
    fn start_pipeline(&self, spec: &PipelineSpec) -> Option<Result<Pipeline, StartError>> {
        let spec = spec.clone();
        run_start(
            move |cancel| Pipeline::start(&spec, cancel),
            || self.should_run(),
        )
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
            if p.share_ended() {
                log::warn!(
                    "buffer: the screen share was stopped; resume the buffer to share again"
                );
                g.halted = true;
            } else {
                let delay = g.backoff.fail(Instant::now());
                log::warn!("buffer: pipeline failed; next try in {} s", delay.as_secs());
            }
            drop(g);
            let stopped = p.stop();
            g = lock(&self.inner);
            g.refresh_retained(&stopped, Instant::now());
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
                let stopped = p.stop();
                lock(&self.inner).refresh_retained(&stopped, Instant::now());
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

    /// Pause: stop the pipeline before the return. Resume: the controller
    /// starts the pipeline, so the call does not wait for the portal
    /// dialog.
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
        if paused {
            self.reconcile();
        } else {
            self.wake_controller();
        }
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
            hotkey_hint: lock(&self.hotkey).hint.clone(),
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
        let exe = self.job_exe.clone().unwrap_or_else(self_exe);
        let job = shrink_job::JobSpec {
            input: input.to_path_buf(),
            output: output.clone(),
            target_mb,
            profile: spec.profile.clone(),
            software: matches!(spec.preference, BackendPreference::Software),
        };
        match shrink_job::run_in_child(&exe, &job, &self.stop, gone) {
            Ok((bytes, encoder)) => {
                log::info!("shrink: {} ({bytes} bytes, {encoder})", output.display());
            }
            Err(e) => {
                // `reserve_shrunk_path` made the file. No result: remove it.
                let _ = std::fs::remove_file(&output);
                return Err(format!("shrink failed: {e}"));
            }
        }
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
            Request::Info => Response::Info(self.info()),
            Request::Restart => {
                self.restart.store(true, Ordering::Relaxed);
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
                d.wait_for_wake();
            }
        })
}

/// Run `start` on a helper thread and wait for it. When `keep` turns
/// false (pause, halt, stop, the allowlist app is gone), cancel the start
/// and join the helper. The portal session then closes before the
/// return, so the token file is complete before an exec, and no second
/// start can run beside this one. `None`: the start was cancelled; a
/// pipeline that started first is dropped (stopped).
fn run_start<T: Send + 'static>(
    start: impl FnOnce(&Cancel) -> Result<T, StartError> + Send + 'static,
    keep: impl Fn() -> bool,
) -> Option<Result<T, StartError>> {
    let cancel = Cancel::default();
    let (tx, rx) = mpsc::channel();
    let helper = {
        let cancel = cancel.clone();
        std::thread::Builder::new()
            .name("revry-start".into())
            .spawn(move || {
                let _ = tx.send(start(&cancel));
            })
    };
    let helper = match helper {
        Ok(h) => h,
        Err(e) => return Some(Err(StartError::Failed(format!("start thread: {e}")))),
    };
    let result = loop {
        match rx.recv_timeout(START_POLL) {
            Ok(r) => break Some(r),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !keep() {
                    cancel.cancel();
                    break None;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Some(Err(StartError::Failed("start thread ended".into())));
            }
        }
    };
    if result.is_none() {
        drop(rx.recv());
    }
    let _ = helper.join();
    result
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

fn handle_client(stream: UnixStream, daemon: &Daemon) -> io::Result<()> {
    serve_client(stream, daemon, CLIENT_IDLE)
}

/// Answer the requests of one client. A client that sends no request for
/// `idle`, or does not read an answer for [`CLIENT_WRITE`], is dropped, so
/// a stuck client never holds a thread.
fn serve_client(mut stream: UnixStream, daemon: &Daemon, idle: Duration) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(idle))?;
    stream.set_write_timeout(Some(CLIENT_WRITE))?;
    loop {
        let req: Request = match ipc::read_frame(&mut stream) {
            Ok(req) => req,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                log::debug!("client: no request for {} s; closed", idle.as_secs());
                return Ok(());
            }
            Err(e) => {
                let _ = ipc::write_frame(&mut stream, &Response::Error(e.to_string()));
                return Err(e);
            }
        };
        if matches!(req, Request::Shutdown | Request::Restart) {
            if matches!(req, Request::Restart) {
                daemon.restart.store(true, Ordering::Relaxed);
            }
            // Write the reply before triggering stop so `serve` does not exit
            // or exec before the client receives `Response::Ok`.
            let res = ipc::write_frame(&mut stream, &Response::Ok);
            let _ = io::Write::flush(&mut stream);
            daemon.request_stop();
            return res;
        }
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
            Arc::clone(&daemon.hotkey),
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
            job_exe: None,
        };
        Daemon::new(&opts, stop)
    }

    fn synthetic_daemon(config: Config) -> Arc<Daemon> {
        let opts = Options {
            config,
            synthetic: Some(SyntheticVideo::default()),
            buffer_seconds: Some(5),
            desktop: false,
            job_exe: None,
        };
        Daemon::new(&opts, Arc::new(AtomicBool::new(false)))
    }

    #[test]
    fn info_reports_the_dev_profile_and_the_overrides() {
        let fps = SyntheticVideo::default().fps;
        let config = Config {
            encode: EncodeOverrides {
                quality: Some(19),
                fps: Some(24),
                ..EncodeOverrides::default()
            },
            ..Config::default()
        };
        let d = synthetic_daemon(config);
        let Response::Info(info) = d.handle_request(&Request::Info) else {
            panic!("no info");
        };
        assert_eq!(
            (info.gpu, info.vendor, info.profile_error),
            (None, None, None)
        );
        assert_eq!(info.recommended, Some(dev_profile(fps)));
        let active = info.active.unwrap().recommended;
        assert_eq!((active.cqp_value, active.fps), (Some(19), 24));
        assert_eq!(info.hotkey, HotkeyInfo::default());
        // No overrides: active is the dev profile.
        let d = synthetic_daemon(Config::default());
        let Response::Info(info) = d.handle_request(&Request::Info) else {
            panic!("no info");
        };
        assert_eq!(info.active, info.recommended);
    }

    #[test]
    fn restart_sets_the_flags() {
        let d = synthetic_daemon(Config::default());
        assert!(!d.restart_requested() && !d.stop_flag().load(Ordering::Relaxed));
        assert_eq!(d.handle_request(&Request::Restart), Response::Ok);
        assert!(d.restart_requested() && d.stop_flag().load(Ordering::Relaxed));
    }

    #[test]
    fn overrides_apply_before_the_b_frame_clamp() {
        let over = EncodeOverrides {
            b_frames: Some(4),
            ..EncodeOverrides::default()
        };
        let p = finalize_profile(dev_profile(60), &over, Some(2));
        assert_eq!(p.recommended.b_frames, 2);
        let p = finalize_profile(dev_profile(60), &over, Some(8));
        assert_eq!(p.recommended.b_frames, 4);
        // A profile with B-frames and a limit of 0: the clamp wins.
        let p = finalize_profile(dev_profile(60), &over, Some(0));
        assert_eq!(p.recommended.b_frames, 0);
        let p = finalize_profile(dev_profile(60), &over, None);
        assert_eq!(p.recommended.b_frames, 4);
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
    fn a_cancelled_start_is_joined_before_the_return() {
        use std::sync::atomic::AtomicUsize;
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        let keep = Arc::new(AtomicBool::new(true));
        let k = Arc::clone(&keep);
        let flip = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            k.store(false, Ordering::Relaxed);
        });
        let started = Instant::now();
        let r = run_start(
            |cancel: &Cancel| {
                RUNNING.fetch_add(1, Ordering::SeqCst);
                // A portal dialog: it waits until the cancel.
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                // The session close takes some time.
                std::thread::sleep(Duration::from_millis(200));
                RUNNING.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            },
            || keep.load(Ordering::Relaxed),
        );
        flip.join().unwrap();
        assert!(r.is_none());
        // The helper ended before the return: nothing runs beside a next
        // start.
        assert_eq!(RUNNING.load(Ordering::SeqCst), 0);
        assert!(started.elapsed() >= Duration::from_millis(500));
        // A start that ends while wanted gives its result.
        let r = run_start(
            |_: &Cancel| Err::<(), _>(StartError::Failed("x".into())),
            || true,
        );
        assert_eq!(r, Some(Err(StartError::Failed("x".into()))));
    }

    #[test]
    fn resume_returns_before_the_start() {
        let d = synthetic_daemon(Config {
            capture: CaptureMode::Manual,
            ..Config::default()
        });
        assert_eq!(d.handle_request(&Request::Resume), Response::Ok);
        // No controller runs here: the resume only woke it.
        let s = d.status();
        assert!(!s.paused && !s.buffering, "{s:?}");
        assert!(*lock(&d.wake));
    }

    #[test]
    fn an_idle_client_is_dropped() {
        let d = synthetic_daemon(Config::default());
        let (server, mut client) = UnixStream::pair().unwrap();
        let started = Instant::now();
        let t = std::thread::spawn(move || serve_client(server, &d, Duration::from_millis(200)));
        t.join().unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        // The daemon closed its end.
        let mut buf = [0u8; 1];
        assert_eq!(std::io::Read::read(&mut client, &mut buf).unwrap(), 0);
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

    #[test]
    fn resolve_exe_prefers_on_disk_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("revry-daemon");
        std::fs::write(&bin, b"new").unwrap();
        assert_eq!(resolve_exe(Some(&bin)), bin);

        let deleted = PathBuf::from(format!("{} (deleted)", bin.display()));
        assert_eq!(resolve_exe(Some(&deleted)), bin);

        let missing = tmp.path().join("gone (deleted)");
        assert_eq!(resolve_exe(Some(&missing)), PathBuf::from(SELF_EXE));
        assert_eq!(resolve_exe(None), PathBuf::from(SELF_EXE));
    }

    #[test]
    fn shutdown_and_restart_reply_before_serve_exits() {
        let tmp = tempfile::tempdir().unwrap();
        for (i, req) in [Request::Shutdown, Request::Restart]
            .into_iter()
            .cycle()
            .take(10)
            .enumerate()
        {
            let sock = tmp.path().join(format!("s{i}.sock"));
            let listener = bind(&sock).unwrap();
            let d = synthetic_daemon(Config {
                capture: CaptureMode::Manual,
                ..Config::default()
            });
            let server = {
                let d = Arc::clone(&d);
                std::thread::spawn(move || serve(&listener, &d))
            };
            let mut client = UnixStream::connect(&sock).unwrap();
            ipc::write_frame(&mut client, &req).unwrap();
            let resp: Response = ipc::read_frame(&mut client).unwrap();
            assert_eq!(resp, Response::Ok);
            server.join().unwrap();
            assert_eq!(d.restart_requested(), matches!(req, Request::Restart));
        }
    }

    #[test]
    fn refresh_retained_extends_freshness_after_stop() {
        let buf = Arc::new(revry_encode::ReplayBuffer::new(3, 0));
        buf.push(revry_encode::EncodedPacket {
            stream_index: 0,
            pts: 0,
            dts: 0,
            duration: 1_000_000,
            keyframe: true,
            data: vec![1u8; 8].into(),
        });
        let handle = BufferHandle::new(buf, vec![None]);
        let t0 = Instant::now();
        let max_age = Duration::from_secs(3);
        let mut inner = Inner::default();
        inner.retain(&handle, t0, max_age);
        assert!(
            inner
                .fresh_retained(t0 + Duration::from_secs(4), max_age)
                .is_none()
        );
        inner.refresh_retained(&handle, t0 + Duration::from_secs(4));
        assert!(
            inner
                .fresh_retained(t0 + Duration::from_secs(5), max_age)
                .is_some()
        );
    }
}
