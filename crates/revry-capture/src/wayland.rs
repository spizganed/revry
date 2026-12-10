//! Wayland capture: xdg-desktop-portal ScreenCast and a PipeWire stream.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::JoinHandle;

use ashpd::desktop::PersistMode;
use ashpd::desktop::Session;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use crossbeam_channel::{Sender, TrySendError};
use futures_util::StreamExt;
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::buffer::{ChunkFlags, Data};
use spa::param::ParamType;
use spa::param::format::{MediaSubtype, MediaType};
use spa::param::video::{VideoFlags, VideoInfoRaw};
use spa::pod::Pod;

use crate::diagnostics::{
    BackendKind, BufferDataType, BufferInfo, CapturePath, Diagnostics, NegotiatedParams,
    select_path, shm_copy_range, spa_to_drm_fourcc,
};
use crate::formats::{DmaBufFormats, Renegotiation, Step};
use crate::frame::{BufferHold, CapturedFrame, FrameData, monotonic_ns, packed_bytes_per_pixel};
use crate::pacer::FramePacer;
use crate::pw_params;
use crate::syncobj::SyncTimelineDevice;
use crate::token;
use crate::{Cancel, CaptureError, ErrorSlot, report_error};

impl From<ashpd::Error> for CaptureError {
    fn from(e: ashpd::Error) -> Self {
        CaptureError::Portal(e.to_string())
    }
}

impl From<pw::Error> for CaptureError {
    fn from(e: pw::Error) -> Self {
        CaptureError::PipeWire(e.to_string())
    }
}

/// The app ID that Revry registers with the portal.
const APP_ID: &str = "dev.revry.Revry";

/// The app ID that the portal knows this process by. Set by the first
/// [`portal_runtime`] call.
static PORTAL_APP_ID: OnceLock<String> = OnceLock::new();

/// Returns the app ID registered with the portal, or `""` if unregistered.
pub fn portal_app_id() -> &'static str {
    PORTAL_APP_ID.get().map_or("", String::as_str)
}

/// Returns the tokio runtime for all portal calls in the process.
///
/// ashpd keeps one D-Bus connection for the process. Its reader task runs
/// on the runtime that made the first portal call. If that runtime stops,
/// all later portal calls wait forever. Thus every portal call must use
/// this runtime, which lives until the process exits.
///
/// The first call also registers the process as the host app
/// `dev.revry.Revry`. Without it the portal dialog says "unidentifiable
/// application", and GlobalShortcuts refuses the request. The portal accepts
/// the register only when `dev.revry.Revry.desktop` is installed and its
/// `Exec` program is on `PATH`. When the register fails, the portal takes
/// the app ID from the systemd unit of the process (see
/// [`app_id_from_cgroup`]).
pub fn portal_runtime() -> Result<&'static tokio::runtime::Runtime, CaptureError> {
    static RT: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("revry-portal")
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
            .inspect(|rt| {
                let id = ashpd::AppID::try_from(APP_ID).expect("valid app ID");
                let app_id = match rt.block_on(ashpd::register_host_app(id)) {
                    Ok(()) => APP_ID.to_string(),
                    Err(e) => {
                        let cgroup = std::fs::read_to_string("/proc/self/cgroup")
                            .ok()
                            .and_then(|c| app_id_from_cgroup(&c))
                            .unwrap_or_default();
                        log::warn!(
                            "portal: cannot register the app ID {APP_ID} ({e}); the portal \
                             uses {cgroup:?}. Install {APP_ID}.desktop with its Exec \
                             program on PATH"
                        );
                        cgroup
                    }
                };
                let _ = PORTAL_APP_ID.set(app_id);
            })
    })
    .as_ref()
    .map_err(|e| CaptureError::Portal(format!("portal runtime: {e}")))
}

/// The app ID of a host process as xdg-desktop-portal reads it from the
/// systemd unit in `/proc/self/cgroup`: `app[-<launcher>]-<ID>[@<x>].service`
/// or `app[-<launcher>]-<ID>-<x>.scope`. `None` for other units (the
/// portal then uses an empty app ID).
fn app_id_from_cgroup(cgroup: &str) -> Option<String> {
    let unit = cgroup.lines().last()?.rsplit('/').next()?;
    let name = unit.strip_prefix("app-")?;
    let name = if let Some(service) = name.strip_suffix(".service") {
        service.split('@').next()?
    } else {
        name.strip_suffix(".scope")?.rsplit_once('-')?.0
    };
    // A launcher prefix comes before the first `-`. The ID itself has
    // its `-` escaped as `\x2d`.
    let id = name.split_once('-').map_or(name, |(_, id)| id);
    (!id.is_empty()).then(|| id.replace("\\x2d", "-"))
}

/// Returns `true` if the ScreenCast portal answers and offers monitors.
pub fn portal_available() -> bool {
    let Ok(rt) = portal_runtime() else {
        return false;
    };
    rt.block_on(async {
        match Screencast::new().await {
            Ok(p) => p
                .available_source_types()
                .await
                .is_ok_and(|t| t.contains(SourceType::MONITOR)),
            Err(_) => false,
        }
    })
}

/// Commands to the PipeWire loop thread.
enum Cmd {
    Stop,
    /// A DMA-BUF import failed. Remove this modifier (`None`: all
    /// modifiers) and negotiate again.
    DropModifier(Option<u64>),
    /// Give a held buffer back to the producer. `ptr` is the `pw_buffer`
    /// address, `id` the number that `add_buffer` gave it.
    Release {
        ptr: usize,
        id: u64,
    },
    /// The portal session closed: the user stopped the share.
    SessionClosed,
}

/// A running portal session. The proxy and the session stay alive until
/// the capture stops.
struct Portal {
    proxy: Screencast,
    session: Session<Screencast>,
    node_id: u32,
    fd: OwnedFd,
}

/// Opens the portal session and starts the stream. `cancel` ends the
/// wait for the dialog: the session (and its dialog) closes.
async fn open_portal(token_path: Option<&Path>, cancel: &Cancel) -> Result<Portal, CaptureError> {
    let aborted = || CaptureError::Aborted;
    let proxy = cancel.run(Screencast::new()).await.ok_or_else(aborted)??;
    let session = cancel
        .run(proxy.create_session(Default::default()))
        .await
        .ok_or_else(aborted)??;
    let result = cancel
        .run(select_and_start(&proxy, &session, token_path))
        .await
        .ok_or_else(aborted)
        .flatten();
    match result {
        Ok((node_id, fd)) => Ok(Portal {
            proxy,
            session,
            node_id,
            fd,
        }),
        Err(e) => {
            if let Err(close) = session.close().await {
                log::debug!("portal session close failed: {close}");
            }
            Err(e)
        }
    }
}

/// Asks for the source (the dialog, or the restore token) and starts the
/// stream. Returns the PipeWire node and the remote fd.
async fn select_and_start(
    proxy: &Screencast,
    session: &Session<Screencast>,
    token_path: Option<&Path>,
) -> Result<(u32, OwnedFd), CaptureError> {
    let cursor = match proxy.available_cursor_modes().await {
        Ok(m) if m.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
        _ => {
            log::warn!("portal does not offer an embedded cursor; the cursor is hidden");
            CursorMode::HIDDEN
        }
    };
    let app_id = PORTAL_APP_ID.get().map_or("", String::as_str);
    let restore = token_path.and_then(|p| token::load_restore_token(p, app_id));
    proxy
        .select_sources(
            session,
            SelectSourcesOptions::default()
                .set_cursor_mode(cursor)
                .set_sources(SourceType::MONITOR)
                .set_multiple(false)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(restore.as_deref()),
        )
        .await?
        .response()?;
    let streams = proxy
        .start(session, None, Default::default())
        .await?
        .response()?;
    let stream = streams.streams().first().ok_or(CaptureError::NoStream)?;
    // Each start returns a new token. Store it at once, with no await
    // before: a cancel can stop this function only at an await. Never log
    // the token.
    if let (Some(path), Some(new_token)) = (token_path, streams.restore_token())
        && let Err(e) = token::save_restore_token(path, app_id, new_token)
    {
        log::warn!("cannot store the portal restore token: {e}");
    }
    let node_id = stream.pipe_wire_node_id();
    log::info!(
        "portal stream: node {node_id}, size {:?}, cursor {cursor:?}",
        stream.size()
    );
    let fd = proxy
        .open_pipe_wire_remote(session, Default::default())
        .await?;
    Ok((node_id, fd))
}

/// Wayland capture backend.
pub struct WaylandCapture {
    /// Maximum frame rate. Faster frames are dropped before a copy.
    fps: u32,
    diagnostics: Arc<Mutex<Diagnostics>>,
    dmabuf: DmaBufFormats,
    error: ErrorSlot,
    token_path: Option<PathBuf>,
    cmd: Option<pw::channel::Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
}

impl WaylandCapture {
    /// A capture of at most `fps` frames per second.
    pub fn new(fps: u32) -> Self {
        let diag = Diagnostics {
            backend: BackendKind::Wayland,
            ..Default::default()
        };
        Self {
            fps: fps.max(1),
            diagnostics: Arc::new(Mutex::new(diag)),
            dmabuf: DmaBufFormats::default(),
            error: ErrorSlot::default(),
            token_path: token::restore_token_path(),
            cmd: None,
            thread: None,
        }
    }

    pub fn diagnostics(&self) -> Diagnostics {
        self.diagnostics
            .lock()
            .map(|d| d.clone())
            .unwrap_or_default()
    }

    /// Sets the DMA-BUF formats and modifiers to offer at the next start.
    /// Empty (the default): SHM only.
    pub fn set_dmabuf_formats(&mut self, formats: DmaBufFormats) {
        self.dmabuf = formats;
    }

    /// The consumer calls this when a DMA-BUF import fails. The stream
    /// removes `modifier` (`None`: all modifiers) and negotiates again.
    /// When no modifier stays, the stream is SHM only.
    pub fn report_dmabuf_failure(&self, modifier: Option<u64>) {
        if let Some(cmd) = &self.cmd {
            let _ = cmd.send(Cmd::DropModifier(modifier));
        }
    }

    /// `true` while the capture thread runs.
    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// The error that stopped the capture thread, if it stopped by itself.
    pub fn take_error(&self) -> Option<CaptureError> {
        crate::take_error(&self.error)
    }

    /// Opens the portal (the user may see a dialog) and starts the stream.
    /// Blocks until the stream connects, the portal fails, or `cancel`
    /// comes ([`CaptureError::Aborted`]). The capture thread is joined
    /// before an error returns, so no portal call stays behind.
    pub fn start(
        &mut self,
        frames: Sender<CapturedFrame>,
        cancel: &Cancel,
    ) -> Result<(), CaptureError> {
        if self.is_running() {
            return Err(CaptureError::AlreadyRunning);
        }
        // A thread that stopped by itself: join it. Its error stays in the
        // slot until a new start.
        self.stop();
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let (ready_tx, ready_rx) = mpsc::channel();
        let diag = self.diagnostics.clone();
        let dmabuf = self.dmabuf.clone();
        let error = self.error.clone();
        let token_path = self.token_path.clone();
        let fps = self.fps;
        let cancel = cancel.clone();
        let thread = std::thread::Builder::new()
            .name("revry-capture-wayland".into())
            .spawn(move || {
                let start = Start {
                    token_path,
                    cancel,
                    ready: ready_tx,
                };
                capture_thread(start, fps, frames, diag, dmabuf, error);
            })
            .map_err(CaptureError::Io)?;
        match ready_rx.recv() {
            Ok(Ok(cmd)) => {
                self.cmd = Some(cmd);
                self.thread = Some(thread);
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(CaptureError::PipeWire("capture thread ended early".into()))
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(cmd) = self.cmd.take() {
            let _ = cmd.send(Cmd::Stop);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Default for WaylandCapture {
    fn default() -> Self {
        Self::new(60)
    }
}

type Ready = mpsc::Sender<Result<pw::channel::Sender<Cmd>, CaptureError>>;

/// What the capture thread needs until the stream connects.
struct Start {
    token_path: Option<PathBuf>,
    cancel: Cancel,
    ready: Ready,
}

fn capture_thread(
    start: Start,
    fps: u32,
    frames: Sender<CapturedFrame>,
    diag: Arc<Mutex<Diagnostics>>,
    dmabuf: DmaBufFormats,
    error: ErrorSlot,
) {
    let Start {
        token_path,
        cancel,
        ready,
    } = start;
    let rt = match portal_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let portal = match rt.block_on(open_portal(token_path.as_deref(), &cancel)) {
        Ok(p) => p,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let Portal {
        proxy,
        session,
        node_id,
        fd,
    } = portal;
    let session = Arc::new(session);
    let (cmd_tx, cmd_rx) = pw::channel::channel::<Cmd>();
    // The compositor ends the share ("Stop sharing") with the session
    // `Closed` signal.
    let watch = {
        let (session, cmd) = (Arc::clone(&session), cmd_tx.clone());
        rt.spawn(async move {
            match session.receive_closed().await {
                Ok(closed) => {
                    if std::pin::pin!(closed).next().await.is_some() {
                        let _ = cmd.send(Cmd::SessionClosed);
                    }
                }
                Err(e) => log::warn!("portal: cannot watch the session: {e}"),
            }
        })
    };
    let channel = (cmd_tx, cmd_rx);
    // `run_stream` drops its sender when it returns, and the consumer sees
    // the closed channel at once. Keep one sender until the error is stored,
    // so the consumer finds the cause (`ShareEnded`).
    let keep_open = frames.clone();
    if let Err(e) = run_stream((fd, node_id), fps, frames, diag, dmabuf, channel, &ready) {
        // Before connect, `start` waits for the error. After connect, the
        // receiver is gone: store the error for the owner.
        if let Err(mpsc::SendError(Err(e))) = ready.send(Err(e)) {
            report_error(&error, e);
        }
    }
    drop(keep_open);
    watch.abort();
    if let Err(e) = rt.block_on(session.close()) {
        log::debug!("portal session close failed: {e}");
    }
    drop(proxy);
}

/// Live buffers of the stream: `pw_buffer` address to a number. A held
/// buffer goes back to the stream only if its address still has the same
/// number, so a buffer that the stream removed is never queued.
type LiveBuffers = Rc<RefCell<HashMap<usize, u64>>>;

/// How long `on_process` waits for the producer to finish a frame (the
/// acquire point of explicit sync). The producer signals it before it
/// sends the buffer in all normal cases.
const ACQUIRE_TIMEOUT_MS: u64 = 100;

/// Per-stream state that the listener callbacks share.
struct StreamState {
    info: VideoInfoRaw,
    params: NegotiatedParams,
    has_format: bool,
    live: LiveBuffers,
    reneg: Rc<RefCell<Renegotiation>>,
    next_id: u64,
    /// Drops the frames above the maximum frame rate, before the copy or
    /// the buffer hold. The consumer paces again with the same rule.
    pacer: FramePacer,
    /// The error that ends the stream. `run_stream` returns it.
    failure: ErrorSlot,
    /// The stream reached `Streaming` once.
    streamed: bool,
    frames: Sender<CapturedFrame>,
    diag: Arc<Mutex<Diagnostics>>,
    cmd: pw::channel::Sender<Cmd>,
    mainloop: pw::main_loop::MainLoopRc,
    /// Signals and waits on the explicit sync timelines. `None`: no DRM
    /// device with timeline syncobjs; the stream does not ask for sync.
    syncobj: Option<SyncTimelineDevice>,
}

fn pods(bytes: &[Vec<u8>]) -> Vec<&Pod> {
    bytes
        .iter()
        .map(|b| Pod::from_bytes(b).expect("pw_params builds valid pods"))
        .collect()
}

/// Runs the PipeWire stream of the portal node `remote` (the remote fd and
/// the node ID) until stop or failure.
fn run_stream(
    (fd, node_id): (OwnedFd, u32),
    fps: u32,
    frames: Sender<CapturedFrame>,
    diag: Arc<Mutex<Diagnostics>>,
    dmabuf: DmaBufFormats,
    (cmd_tx, cmd_rx): (pw::channel::Sender<Cmd>, pw::channel::Receiver<Cmd>),
    ready: &Ready,
) -> Result<(), CaptureError> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_fd_rc(fd, None)?;
    let stream = pw::stream::StreamRc::new(
        core,
        "revry-capture",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let syncobj = SyncTimelineDevice::open();
    if syncobj.is_none() {
        log::info!("no DRM device with timeline syncobjs: no explicit sync for DMA-BUF");
    }
    let failure = ErrorSlot::default();
    let live = LiveBuffers::default();
    let reneg = Rc::new(RefCell::new(Renegotiation::new(dmabuf.clone())));
    let state = StreamState {
        info: VideoInfoRaw::default(),
        params: NegotiatedParams::default(),
        has_format: false,
        live: live.clone(),
        reneg: reneg.clone(),
        next_id: 1,
        pacer: FramePacer::new(fps),
        failure: failure.clone(),
        streamed: false,
        frames,
        diag: diag.clone(),
        cmd: cmd_tx.clone(),
        mainloop: mainloop.clone(),
        syncobj,
    };

    let listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(|_, st, old, new| {
            log::info!("PipeWire stream state: {old:?} -> {new:?}");
            match new {
                pw::stream::StreamState::Error(msg) => {
                    fail(st, CaptureError::PipeWire(format!("stream error: {msg}")));
                }
                pw::stream::StreamState::Streaming => st.streamed = true,
                // The producer node went away: the compositor ended the
                // share. `Paused` is not an end: a format change also
                // passes through it.
                pw::stream::StreamState::Unconnected if st.streamed => {
                    fail(st, CaptureError::ShareEnded);
                }
                _ => {}
            }
        })
        .param_changed(on_param_changed)
        .add_buffer(|_, st, buf| {
            st.live.borrow_mut().insert(buf as usize, st.next_id);
            st.next_id += 1;
        })
        .remove_buffer(|_, st, buf| {
            st.live.borrow_mut().remove(&(buf as usize));
        })
        .process(on_process)
        .register()?;

    // Commands run from the loop, outside the stream callbacks.
    let loop_stream = stream.clone();
    let quit_loop = mainloop.clone();
    let loop_failure = failure.clone();
    let _attached = cmd_rx.attach(mainloop.loop_(), move |cmd| match cmd {
        Cmd::Stop => quit_loop.quit(),
        Cmd::SessionClosed => {
            report_error(&loop_failure, CaptureError::ShareEnded);
            quit_loop.quit();
        }
        Cmd::Release { ptr, id } => {
            if live.borrow().get(&ptr) == Some(&id) {
                // SAFETY: `ptr` came from `dequeue_raw_buffer` of this
                // stream, and the stream has not removed it (same id).
                unsafe { loop_stream.queue_raw_buffer(ptr as *mut pw::sys::pw_buffer) };
            }
        }
        Cmd::DropModifier(modifier) => {
            // `update_params` can call `param_changed` at once, so the
            // borrow ends before it.
            let (step, shm_only, bytes) = {
                let mut r = reneg.borrow_mut();
                let step = r.on_failure(modifier);
                (
                    step,
                    r.offer().is_empty(),
                    pw_params::enum_formats(r.offer(), fps),
                )
            };
            match step {
                Step::Ignore => {}
                Step::Fail => {
                    report_error(
                        &loop_failure,
                        CaptureError::PipeWire(
                            "the producer keeps a DMA-BUF format that cannot be imported".into(),
                        ),
                    );
                    quit_loop.quit();
                }
                Step::Update => {
                    if shm_only {
                        log::warn!("DMA-BUF import failed; the stream is SHM only");
                    } else {
                        log::warn!(
                            "DMA-BUF import failed with modifier {modifier:#x?}; negotiating again"
                        );
                    }
                    if let Ok(mut d) = diag.lock() {
                        d.renegotiations += 1;
                    }
                    if let Err(e) = loop_stream.update_params(&mut pods(&bytes)) {
                        report_error(
                            &loop_failure,
                            CaptureError::PipeWire(format!("cannot update the formats: {e}")),
                        );
                        quit_loop.quit();
                    }
                }
            }
        }
    });

    let bytes = pw_params::enum_formats(&dmabuf, fps);
    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut pods(&bytes),
    )?;
    if ready.send(Ok(cmd_tx)).is_err() {
        return Ok(());
    }
    mainloop.run();
    // Our own disconnect is not an end of the share: remove the listener
    // first.
    drop(listener);
    let _ = stream.disconnect();
    match crate::take_error(&failure) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Ends the stream with `e`. `run_stream` returns the error.
fn fail(st: &StreamState, e: CaptureError) {
    report_error(&st.failure, e);
    st.mainloop.quit();
}

fn on_param_changed(
    stream: &pw::stream::Stream,
    st: &mut StreamState,
    id: u32,
    param: Option<&Pod>,
) {
    let Some(param) = param else { return };
    if id != ParamType::Format.as_raw() {
        return;
    }
    match spa::param::format_utils::parse_format(param) {
        Ok((MediaType::Video, MediaSubtype::Raw)) => {}
        _ => return,
    }
    if let Err(e) = st.info.parse(param) {
        log::warn!("cannot parse the negotiated video format: {e:?}");
        return;
    }
    let has_modifier = st.info.flags().contains(VideoFlags::MODIFIER);
    let modifier = has_modifier.then(|| st.info.modifier());
    let spa_raw = st.info.format().as_raw();
    let size = st.info.size();
    st.params.modifier = modifier;
    st.reneg.borrow_mut().on_format(modifier);
    st.has_format = true;
    if let Ok(mut d) = st.diag.lock() {
        d.set_format(
            Some(spa_raw),
            spa_to_drm_fourcc(spa_raw),
            size.width,
            size.height,
            modifier,
        );
        log::info!("negotiated: {}", d.summary());
    }
    // The compositor sends frames at most at `maxFramerate`. 0/1: the
    // producer does not support the property and sends at its own rate.
    let max = st.info.max_framerate();
    let rate = st.info.framerate();
    log::info!(
        "negotiated frame rate: {}/{} (max {}/{}), Revry asks for {} fps",
        rate.num,
        rate.denom,
        max.num,
        max.denom,
        st.pacer.fps()
    );
    // Mutter on NVIDIA gives DMA-BUF buffers only with explicit sync. The
    // sync Buffers param comes first, so a producer that offers both uses
    // it. Other producers take the plain DMA-BUF param.
    let sync = has_modifier && st.syncobj.is_some();
    let mut bytes = Vec::with_capacity(4);
    if sync {
        bytes.push(pw_params::serialize(
            pw_params::buffers_param_sync_timeline(),
        ));
        bytes.push(pw_params::serialize(pw_params::meta_sync_timeline_param()));
    }
    bytes.push(pw_params::serialize(pw_params::buffers_param(has_modifier)));
    bytes.push(pw_params::serialize(pw_params::meta_header_param()));
    if let Err(e) = stream.update_params(&mut pods(&bytes)) {
        log::error!("cannot set buffer params: {e}");
    }
}

/// Duplicates an fd with `FD_CLOEXEC`. The frame owns the copy.
fn dup_fd(raw: i64) -> Option<OwnedFd> {
    let raw = i32::try_from(raw).ok().filter(|r| *r >= 0)?;
    // SAFETY: fcntl with F_DUPFD_CLOEXEC does not touch memory. A bad fd
    // returns -1.
    let new = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
    // SAFETY: `new` is a fresh fd that nothing else owns.
    (new >= 0).then(|| unsafe { OwnedFd::from_raw_fd(new) })
}

/// The release point of a buffer with explicit sync. The producer reuses
/// the buffer only after the point signals. The point signals on drop.
struct ReleasePoint {
    dev: SyncTimelineDevice,
    timeline: OwnedFd,
    point: u64,
}

impl Drop for ReleasePoint {
    fn drop(&mut self) {
        if let Err(e) = self.dev.signal(self.timeline.as_raw_fd(), self.point) {
            log::warn!("cannot signal the release point of a buffer: errno {e}");
        }
    }
}

/// A dequeued buffer. It goes back to the stream on drop, unless `keep`
/// takes it out.
struct Dequeued<'a> {
    stream: &'a pw::stream::Stream,
    ptr: *mut pw::sys::pw_buffer,
    release: Option<ReleasePoint>,
}

impl Dequeued<'_> {
    /// The image planes, the header PTS (0 if none) and the acquire point
    /// (timeline fd and point) of explicit sync.
    ///
    /// With `SPA_META_SyncTimeline`, the last two data blocks are the
    /// acquire and the release timeline. They are not in the planes. The
    /// buffer then holds its release point. `dev` is `None` when the
    /// stream did not ask for explicit sync.
    fn planes(
        &mut self,
        dev: Option<&SyncTimelineDevice>,
    ) -> (&mut [Data], u64, Option<(i32, u64)>) {
        // SAFETY: `ptr` is a buffer of this stream that is not queued.
        // PipeWire keeps the `spa_buffer`, its data and its metadata valid
        // until the buffer goes back to the stream. `Data` is a
        // transparent wrapper of `spa_data`.
        unsafe {
            let buf = (*self.ptr).buffer;
            if buf.is_null() {
                return (&mut [], 0, None);
            }
            let header = spa::sys::spa_buffer_find_meta_data(
                buf,
                spa::sys::SPA_META_Header,
                std::mem::size_of::<spa::sys::spa_meta_header>(),
            ) as *const spa::sys::spa_meta_header;
            let pts = if header.is_null() {
                0
            } else {
                (*header).pts.max(0) as u64
            };
            let n = (*buf).n_datas as usize;
            if n == 0 || (*buf).datas.is_null() {
                return (&mut [], pts, None);
            }
            let datas = std::slice::from_raw_parts_mut((*buf).datas.cast::<Data>(), n);
            let timeline = spa::sys::spa_buffer_find_meta_data(
                buf,
                spa::sys::SPA_META_SyncTimeline,
                std::mem::size_of::<spa::sys::spa_meta_sync_timeline>(),
            ) as *const spa::sys::spa_meta_sync_timeline;
            let Some(dev) = dev.filter(|_| !timeline.is_null() && n >= 3) else {
                return (datas, pts, None);
            };
            let (planes, sync) = datas.split_at_mut(n - 2);
            let acquire = (sync[0].as_raw().fd, (*timeline).acquire_point);
            let release = (sync[1].as_raw().fd, (*timeline).release_point);
            let is_syncobj = sync
                .iter()
                .all(|d| d.as_raw().type_ == spa::sys::SPA_DATA_SyncObj);
            let Some(timeline) = dup_fd(release.0).filter(|_| is_syncobj) else {
                // Without its timelines the buffer cannot be used.
                return (&mut [], pts, None);
            };
            self.release = Some(ReleasePoint {
                dev: dev.clone(),
                timeline,
                point: release.1,
            });
            let acquire_fd = i32::try_from(acquire.0).unwrap_or(-1);
            (planes, pts, Some((acquire_fd, acquire.1)))
        }
    }

    /// Keeps the buffer out of the stream. Returns its address and its
    /// release point.
    fn keep(mut self) -> (usize, Option<ReleasePoint>) {
        let release = self.release.take();
        let ptr = std::mem::replace(&mut self.ptr, std::ptr::null_mut()) as usize;
        (ptr, release)
    }
}

impl Drop for Dequeued<'_> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // Revry did not read the buffer: release it before the producer
            // gets it back.
            drop(self.release.take());
            // SAFETY: `ptr` came from `dequeue_raw_buffer` of this stream
            // and is not queued yet.
            unsafe { self.stream.queue_raw_buffer(self.ptr) };
        }
    }
}

/// Gives a held buffer back to the stream when it drops.
struct Release {
    cmd: pw::channel::Sender<Cmd>,
    ptr: usize,
    id: u64,
    /// Signals before the buffer goes back. The consumer drops the frame
    /// only after its GPU copy is complete.
    release: Option<ReleasePoint>,
}

impl Drop for Release {
    fn drop(&mut self) {
        drop(self.release.take());
        // After the stream stops, the loop is gone and the send fails.
        // The stream then owns no buffers, so nothing is lost.
        let _ = self.cmd.send(Cmd::Release {
            ptr: self.ptr,
            id: self.id,
        });
    }
}

fn on_process(stream: &pw::stream::Stream, st: &mut StreamState) {
    // SAFETY: `stream` is live. A null result means no buffer.
    let ptr = unsafe { stream.dequeue_raw_buffer() };
    if ptr.is_null() {
        return;
    }
    let mut buffer = Dequeued {
        stream,
        ptr,
        release: None,
    };
    // `planes` first: a buffer with explicit sync must signal its release
    // point on every return path.
    let (datas, header_pts, acquire) = buffer.planes(st.syncobj.as_ref());
    if !st.has_format {
        return;
    }
    let pts_ns = if header_pts > 0 {
        header_pts
    } else {
        monotonic_ns()
    };
    if datas.is_empty() {
        return;
    }
    // A frame above the target rate goes back to the producer at once.
    if st.pacer.accept(pts_ns).is_none() {
        return;
    }

    let raw = *datas[0].as_raw();
    let chunk = datas[0].chunk();
    let (chunk_size, chunk_offset, chunk_stride) = (chunk.size(), chunk.offset(), chunk.stride());
    let info = BufferInfo {
        data_type: BufferDataType::from_raw(raw.type_),
        mapped: !raw.data.is_null(),
        corrupted: chunk.flags().contains(ChunkFlags::CORRUPTED),
        chunk_size,
    };
    let decision = select_path(&st.params, &info);
    if let Ok(mut d) = st.diag.lock()
        && d.record_buffer(info.data_type, decision, chunk_size)
    {
        log::info!("buffer path: {}", d.summary());
    }

    let spa_raw = st.info.format().as_raw();
    let Some(format) = spa_to_drm_fourcc(spa_raw) else {
        return;
    };
    let size = st.info.size();
    let data = match decision.path {
        CapturePath::Skip => return,
        CapturePath::Shm => {
            let bpp = packed_bytes_per_pixel(format).unwrap_or(4);
            let stride = u32::try_from(chunk_stride)
                .ok()
                .filter(|s| *s > 0)
                .unwrap_or(size.width * bpp);
            let range = shm_copy_range(chunk_offset, chunk_size, stride, size.height, raw.maxsize);
            match (range, datas[0].data()) {
                (Some(r), Some(mem)) => FrameData::Shm {
                    bytes: Arc::new(mem[r].to_vec()),
                    stride,
                },
                _ => {
                    count_drop(&st.diag);
                    return;
                }
            }
        }
        CapturePath::DmaBuf => {
            // The producer may still render into the buffer: wait for the
            // acquire point before the GPU import reads it.
            if let (Some(dev), Some((fd, point))) = (&st.syncobj, acquire)
                && let Err(e) = dev.wait(fd, point, ACQUIRE_TIMEOUT_MS)
            {
                log::debug!("DMA-BUF acquire point did not signal: errno {e}");
                count_drop(&st.diag);
                return;
            }
            let mut fds = Vec::with_capacity(datas.len());
            let mut offsets = Vec::with_capacity(datas.len());
            let mut strides = Vec::with_capacity(datas.len());
            for d in datas.iter() {
                let Some(fd) = dup_fd(d.as_raw().fd) else {
                    count_drop(&st.diag);
                    return;
                };
                fds.push(fd);
                offsets.push(d.chunk().offset());
                strides.push(d.chunk().stride().max(0) as u32);
            }
            let Some(&id) = st.live.borrow().get(&(ptr as usize)) else {
                count_drop(&st.diag);
                return;
            };
            // The consumer reads the buffer on the GPU after this callback.
            // The frame holds the buffer until then.
            let (ptr, release) = buffer.keep();
            let release = Release {
                cmd: st.cmd.clone(),
                ptr,
                id,
                release,
            };
            FrameData::DmaBuf {
                fds,
                offsets,
                strides,
                modifier: st.params.modifier.unwrap_or(crate::frame::drm::MOD_INVALID),
                hold: Some(BufferHold::new(Box::new(release))),
            }
        }
    };
    let frame = CapturedFrame {
        width: size.width,
        height: size.height,
        format,
        spa_format: Some(spa_raw),
        pts_ns,
        data,
    };
    match st.frames.try_send(frame) {
        Ok(()) => {
            if let Ok(mut d) = st.diag.lock() {
                d.frames += 1;
            }
        }
        Err(TrySendError::Full(_)) => count_drop(&st.diag),
        Err(TrySendError::Disconnected(_)) => st.mainloop.quit(),
    }
}

fn count_drop(diag: &Mutex<Diagnostics>) {
    if let Ok(mut d) = diag.lock() {
        d.dropped += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_id_comes_from_the_systemd_unit() {
        let id = |unit: &str| {
            app_id_from_cgroup(&format!(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/{unit}\n"
            ))
        };
        assert_eq!(
            id("app-dev.revry.Revry@12ab.service").as_deref(),
            Some("dev.revry.Revry")
        );
        assert_eq!(
            id("app-gnome-dev.revry.Revry-4242.scope").as_deref(),
            Some("dev.revry.Revry")
        );
        assert_eq!(
            id("app-org.a\\x2db.C-7.scope").as_deref(),
            Some("org.a-b.C")
        );
        assert_eq!(id("revry-daemon.service"), None);
        assert_eq!(app_id_from_cgroup(""), None);
    }
}
