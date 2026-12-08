//! Revry daemon: the pipeline owner, the IPC server, the capture-mode
//! controller, hotkeys, the tray and the save cue.

pub mod allowlist;
pub mod convert;
pub mod cue;
pub mod hotkey;
pub mod logger;
pub mod pipeline;
pub mod tray;

use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use revry_audio::RoutingRules;
use revry_core::ipc::{self, Request, Response, StatusInfo};
use revry_core::{CaptureMode, Config, ContainerKind, GpuProfile, ProfileSet};
use revry_encode::{BackendPreference, Container, DEFAULT_AUDIO_BITRATE};

use pipeline::{BufferHandle, Pipeline, PipelineSpec, Source, SyntheticVideo};

/// How often the allowlist watcher reads `/proc`.
pub const ALLOWLIST_POLL: Duration = Duration::from_secs(2);
/// Wait before a new start after a failed start.
const RETRY_AFTER: Duration = Duration::from_secs(10);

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
    })
}

#[derive(Default)]
struct Inner {
    /// The user paused the buffer.
    paused: bool,
    /// The capture mode wants the pipeline (allowlist: an app runs).
    wanted: bool,
    pipeline: Option<Pipeline>,
    /// The buffer of the last stopped pipeline. A clip while paused uses it.
    retained: Option<BufferHandle>,
    /// Drops of stopped pipelines.
    old_drops: u64,
    retry_at: Option<Instant>,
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

    /// Start or stop the pipeline to match the state.
    pub fn reconcile(&self) {
        let _control = lock(&self.control);
        let mut g = lock(&self.inner);
        if g.pipeline.as_ref().is_some_and(Pipeline::failed) {
            let p = g.pipeline.take().expect("pipeline");
            g.old_drops += p.drops();
            drop(g);
            let h = p.stop();
            g = lock(&self.inner);
            g.retained = Some(h);
            g.retry_at = Some(Instant::now() + Duration::from_secs(2));
        }
        let should_run = !g.paused && g.wanted && !self.stop.load(Ordering::Relaxed);
        match (&g.pipeline, should_run) {
            (None, true) => {
                let Ok(spec) = &self.spec else {
                    return;
                };
                if g.retry_at.is_some_and(|t| Instant::now() < t) {
                    return;
                }
                drop(g);
                let started = Pipeline::start(spec);
                let mut g = lock(&self.inner);
                match started {
                    Ok(p) => {
                        log::info!("buffer: started ({} s)", spec.buffer_seconds);
                        g.pipeline = Some(p);
                        g.retained = None;
                        g.retry_at = None;
                    }
                    Err(e) => {
                        log::error!("buffer: cannot start: {e}");
                        g.retry_at = Some(Instant::now() + RETRY_AFTER);
                    }
                }
            }
            (Some(_), false) => {
                let p = g.pipeline.take().expect("pipeline");
                g.old_drops += p.drops();
                drop(g);
                let h = p.stop();
                lock(&self.inner).retained = Some(h);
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
            // A user resume tries at once.
            g.retry_at = None;
        }
        self.reconcile();
    }

    pub fn status(&self) -> StatusInfo {
        let g = lock(&self.inner);
        let handle = g
            .pipeline
            .as_ref()
            .map(Pipeline::handle)
            .or(g.retained.as_ref());
        StatusInfo {
            buffering: g.pipeline.is_some(),
            paused: g.paused,
            buffer_seconds: handle.map_or(0, BufferHandle::seconds),
            drops: g.old_drops + g.pipeline.as_ref().map_or(0, Pipeline::drops),
        }
    }

    /// Save the buffer to a new file in a worker thread and wait for it.
    /// Then play the save cue (in the background).
    pub fn clip(&self) -> Result<PathBuf, String> {
        let handle = {
            let g = lock(&self.inner);
            g.pipeline
                .as_ref()
                .map(|p| p.handle().clone())
                .or_else(|| g.retained.clone())
        };
        let (snap, streams) = handle
            .and_then(|h| h.snapshot())
            .ok_or("the replay buffer is empty")?;
        let dir = self.save_dir.clone();
        let container = self.config.container;
        let worker = std::thread::Builder::new()
            .name("revry-save".into())
            .spawn(move || -> Result<PathBuf, String> {
                std::fs::create_dir_all(&dir)
                    .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
                let path = revry_core::config::new_clip_path(&dir, container);
                let c = match container {
                    ContainerKind::Mkv => Container::Mkv,
                    ContainerKind::Mp4 => Container::Mp4,
                };
                revry_encode::save(&snap, &streams, &path, c)
                    .map_err(|e| format!("save failed: {e}"))?;
                Ok(path)
            })
            .map_err(|e| format!("save thread: {e}"))?;
        let path = worker.join().map_err(|_| "save thread panicked")??;
        log::info!("clip: {}", path.display());
        self.cue(&path);
        Ok(path)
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

    /// Stop the pipeline for exit.
    pub fn shutdown(&self) {
        self.request_stop();
        self.reconcile();
    }

    /// Apply one request.
    pub fn handle_request(&self, req: &Request) -> Response {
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
        }
    }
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
        let resp = daemon.handle_request(&req);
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
