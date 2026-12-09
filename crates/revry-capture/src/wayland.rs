//! Wayland capture: xdg-desktop-portal ScreenCast and a PipeWire stream.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::JoinHandle;

use ashpd::desktop::PersistMode;
use ashpd::desktop::Session;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use crossbeam_channel::{Sender, TrySendError};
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
use crate::token;
use crate::{CaptureError, ErrorSlot, report_error};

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
/// `Exec` program is on `PATH`.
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
                let id = ashpd::AppID::try_from("dev.revry.Revry").expect("valid app ID");
                if let Err(e) = rt.block_on(ashpd::register_host_app(id)) {
                    log::warn!(
                        "portal: cannot register the app ID dev.revry.Revry ({e}). \
                         Install dev.revry.Revry.desktop with its Exec program on PATH"
                    );
                }
            })
    })
    .as_ref()
    .map_err(|e| CaptureError::Portal(format!("portal runtime: {e}")))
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
}

/// A running portal session. The proxy and the session stay alive until
/// the capture stops.
struct Portal {
    proxy: Screencast,
    session: Session<Screencast>,
    node_id: u32,
    fd: OwnedFd,
}

async fn open_portal(token_path: Option<&Path>) -> Result<Portal, CaptureError> {
    let proxy = Screencast::new().await?;
    let session = proxy.create_session(Default::default()).await?;
    let cursor = match proxy.available_cursor_modes().await {
        Ok(m) if m.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
        _ => {
            log::warn!("portal does not offer an embedded cursor; the cursor is hidden");
            CursorMode::HIDDEN
        }
    };
    let restore = token_path.and_then(token::load_restore_token);
    proxy
        .select_sources(
            &session,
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
        .start(&session, None, Default::default())
        .await?
        .response()?;
    // Each start returns a new token. Store it. Never log the token.
    if let (Some(path), Some(new_token)) = (token_path, streams.restore_token())
        && let Err(e) = token::save_restore_token(path, new_token)
    {
        log::warn!("cannot store the portal restore token: {e}");
    }
    let stream = streams
        .streams()
        .first()
        .ok_or_else(|| CaptureError::Portal("portal returned no stream".into()))?;
    let node_id = stream.pipe_wire_node_id();
    log::info!(
        "portal stream: node {node_id}, size {:?}, cursor {cursor:?}",
        stream.size()
    );
    let fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await?;
    Ok(Portal {
        proxy,
        session,
        node_id,
        fd,
    })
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
    /// Blocks until the stream connects or the portal fails.
    pub fn start(&mut self, frames: Sender<CapturedFrame>) -> Result<(), CaptureError> {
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
        let thread = std::thread::Builder::new()
            .name("revry-capture-wayland".into())
            .spawn(move || {
                capture_thread(token_path, fps, frames, diag, dmabuf, error, ready_tx);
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

fn capture_thread(
    token_path: Option<PathBuf>,
    fps: u32,
    frames: Sender<CapturedFrame>,
    diag: Arc<Mutex<Diagnostics>>,
    dmabuf: DmaBufFormats,
    error: ErrorSlot,
    ready: Ready,
) {
    let rt = match portal_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let portal = match rt.block_on(open_portal(token_path.as_deref())) {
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
    if let Err(e) = run_stream(fd, node_id, fps, frames, diag, dmabuf, &ready) {
        // Before connect, `start` waits for the error. After connect, the
        // receiver is gone: store the error for the owner.
        if let Err(mpsc::SendError(Err(e))) = ready.send(Err(e)) {
            report_error(&error, e);
        }
    }
    if let Err(e) = rt.block_on(session.close()) {
        log::debug!("portal session close failed: {e}");
    }
    drop(proxy);
}

/// Live buffers of the stream: `pw_buffer` address to a number. A held
/// buffer goes back to the stream only if its address still has the same
/// number, so a buffer that the stream removed is never queued.
type LiveBuffers = Rc<RefCell<HashMap<usize, u64>>>;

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
    frames: Sender<CapturedFrame>,
    diag: Arc<Mutex<Diagnostics>>,
    cmd: pw::channel::Sender<Cmd>,
    mainloop: pw::main_loop::MainLoopRc,
}

fn pods(bytes: &[Vec<u8>]) -> Vec<&Pod> {
    bytes
        .iter()
        .map(|b| Pod::from_bytes(b).expect("pw_params builds valid pods"))
        .collect()
}

fn run_stream(
    fd: OwnedFd,
    node_id: u32,
    fps: u32,
    frames: Sender<CapturedFrame>,
    diag: Arc<Mutex<Diagnostics>>,
    dmabuf: DmaBufFormats,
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

    let (cmd_tx, cmd_rx) = pw::channel::channel::<Cmd>();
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
        frames,
        diag: diag.clone(),
        cmd: cmd_tx.clone(),
        mainloop: mainloop.clone(),
    };

    let _listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(|_, st, old, new| {
            log::info!("PipeWire stream state: {old:?} -> {new:?}");
            if let pw::stream::StreamState::Error(msg) = new {
                fail(st, CaptureError::PipeWire(format!("stream error: {msg}")));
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
    let bytes = [
        pw_params::serialize(pw_params::buffers_param(has_modifier)),
        pw_params::serialize(pw_params::meta_header_param()),
    ];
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

/// A dequeued buffer. It goes back to the stream on drop, unless `keep`
/// takes it out.
struct Dequeued<'a> {
    stream: &'a pw::stream::Stream,
    ptr: *mut pw::sys::pw_buffer,
}

impl Dequeued<'_> {
    /// The buffer data planes and the header PTS (0 if none).
    fn datas_and_pts(&mut self) -> (&mut [Data], u64) {
        // SAFETY: `ptr` is a buffer of this stream that is not queued.
        // PipeWire keeps the `spa_buffer`, its data and its metadata valid
        // until the buffer goes back to the stream. `Data` is a
        // transparent wrapper of `spa_data`.
        unsafe {
            let buf = (*self.ptr).buffer;
            if buf.is_null() {
                return (&mut [], 0);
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
                return (&mut [], pts);
            }
            (
                std::slice::from_raw_parts_mut((*buf).datas.cast::<Data>(), n),
                pts,
            )
        }
    }

    /// Keeps the buffer out of the stream. Returns its address.
    fn keep(mut self) -> usize {
        std::mem::replace(&mut self.ptr, std::ptr::null_mut()) as usize
    }
}

impl Drop for Dequeued<'_> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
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
}

impl Drop for Release {
    fn drop(&mut self) {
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
    let mut buffer = Dequeued { stream, ptr };
    if !st.has_format {
        return;
    }
    let (datas, header_pts) = buffer.datas_and_pts();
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
                    bytes: mem[r].to_vec(),
                    stride,
                },
                _ => {
                    count_drop(&st.diag);
                    return;
                }
            }
        }
        CapturePath::DmaBuf => {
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
            let release = Release {
                cmd: st.cmd.clone(),
                ptr: buffer.keep(),
                id,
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
