//! Windows Graphics Capture (WGC) backend, the Windows default.
//!
//! DXGI Desktop Duplication adds GPU work to every present of every app
//! while it runs. WGC gets the desktop image from the compositor, so a
//! game pays much less. Windows draws the pointer. On Windows 11 the
//! yellow capture border is turned off, and on 24H2 `MinUpdateInterval`
//! caps the update rate at the source. Both are skipped where Windows has
//! no support.
//!
//! Monitor choice, the D3D11 device and the frame kinds (CPU copies, or
//! D3D11 textures with `set_gpu_frames`) are the same as in `win_dxgi`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess,
    GraphicsCaptureAccessKind, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::Interface;

use crate::diagnostics::{BackendKind, CapturePath, Diagnostics};
use crate::dxgi_util::Cursor;
use crate::frame::{CapturedFrame, FrameData, drm, monotonic_ns};
use crate::pacer::FramePacer;
use crate::win_dxgi::{
    D3d, MONITOR_CHECK, OpenError, TexturePool, cpu_frame, deliver, device_for, find_output,
    foreground_monitor, make_texture,
};
use crate::{CaptureError, ErrorSlot, report_error, take_error};

/// Frame pool buffers: the backend holds the newest frame, the compositor
/// fills the others.
const BUFFERS: i32 = 3;
/// Poll period while the consumer is behind.
const POLL: Duration = Duration::from_millis(2);
/// Longest wait for a new frame: stop and the monitor check run at least
/// this often.
const FRAME_WAIT: Duration = Duration::from_millis(20);

/// Set by the pool's `FrameArrived` event, so the loop sleeps until a frame
/// comes instead of polling every 2 ms (500 wakeups a second on a still
/// desktop).
#[derive(Default)]
struct Arrived {
    flag: Mutex<bool>,
    cv: Condvar,
}

impl Arrived {
    fn notify(&self) {
        if let Ok(mut f) = self.flag.lock() {
            *f = true;
            self.cv.notify_one();
        }
    }

    /// Wait until a frame arrived since the last wait, at most `timeout`.
    fn wait(&self, timeout: Duration) {
        let Ok(f) = self.flag.lock() else {
            return thread::sleep(POLL);
        };
        if let Ok((mut f, _)) = self.cv.wait_timeout_while(f, timeout, |f| !*f) {
            *f = false;
        }
    }
}

fn win(what: &str) -> impl Fn(windows::core::Error) -> CaptureError + '_ {
    move |e| CaptureError::Windows(format!("{what}: {e}"))
}

fn open_err(e: OpenError) -> CaptureError {
    match e {
        OpenError::Transient(m) => CaptureError::Windows(m),
        OpenError::Fatal(e) => e,
    }
}

/// `true` when this Windows has WGC (Windows 10 1903 and later).
pub fn supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// WGC capture of one monitor.
pub struct WgcCapture {
    fps: u32,
    /// `None`: the monitor of the focused window.
    monitor_index: Option<u32>,
    stop: Arc<AtomicBool>,
    gpu: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    error: ErrorSlot,
    diag: Arc<Mutex<Diagnostics>>,
}

impl WgcCapture {
    pub fn new(fps: u32, monitor_index: Option<u32>) -> Self {
        let diag = Diagnostics {
            backend: BackendKind::Wgc,
            path: Some(CapturePath::Shm),
            drm_fourcc: Some(drm::ARGB8888),
            ..Default::default()
        };
        Self {
            fps: fps.max(1),
            monitor_index,
            stop: Arc::new(AtomicBool::new(false)),
            gpu: Arc::new(AtomicBool::new(false)),
            thread: None,
            error: ErrorSlot::default(),
            diag: Arc::new(Mutex::new(diag)),
        }
    }

    pub fn start(&mut self, sender: Sender<CapturedFrame>) -> Result<(), CaptureError> {
        if self.is_running() {
            return Err(CaptureError::AlreadyRunning);
        }
        // Borderless capture needs this once per process. Unpackaged apps
        // get it without a prompt; older Windows has no such call.
        match GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
            .and_then(|op| op.get())
        {
            Ok(s) => log::debug!("wgc: borderless access {s:?}"),
            Err(e) => log::debug!("wgc: borderless access: {e}"),
        }
        self.stop.store(false, Ordering::SeqCst);
        let stop = Arc::clone(&self.stop);
        let error = Arc::clone(&self.error);
        let diag = Arc::clone(&self.diag);
        let gpu = Arc::clone(&self.gpu);
        let (fps, monitor_index) = (self.fps, self.monitor_index);
        // The WinRT objects stay on the capture thread (they are not
        // `Send`); it reports the open result back.
        let (opened_tx, opened_rx) = std::sync::mpsc::channel();
        let handle = thread::Builder::new()
            .name("revry-wgc".into())
            .spawn(move || {
                revry_core::debug::set_thread_priority("capture");
                let session = match Session::open(monitor_index, None, fps) {
                    Ok(s) => {
                        let _ = opened_tx.send(Ok(()));
                        s
                    }
                    Err(e) => {
                        let _ = opened_tx.send(Err(e));
                        return;
                    }
                };
                if let Err(e) = run_loop(session, monitor_index, fps, &sender, &stop, &gpu, &diag) {
                    report_error(&error, e);
                }
            })
            .map_err(CaptureError::Io)?;
        let opened = opened_rx
            .recv()
            .unwrap_or_else(|_| Err(CaptureError::Windows("the capture thread died".into())));
        if let Err(e) = opened {
            let _ = handle.join();
            return Err(e);
        }
        self.thread = Some(handle);
        Ok(())
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }

    /// See [`crate::win_dxgi::DxgiCapture::set_gpu_frames`].
    pub fn set_gpu_frames(&self, on: bool) {
        if self.gpu.swap(on, Ordering::Relaxed) != on {
            log::info!("wgc: {} frames", if on { "GPU (D3D11)" } else { "CPU" });
            if let Ok(mut d) = self.diag.lock() {
                d.path = Some(if on {
                    CapturePath::DmaBuf
                } else {
                    CapturePath::Shm
                });
            }
        }
    }

    /// A DXGI capture with the same settings, for a start that failed.
    pub fn to_dxgi(&self) -> crate::win_dxgi::DxgiCapture {
        let d = crate::win_dxgi::DxgiCapture::new(self.fps, self.monitor_index);
        d.set_gpu_frames(self.gpu.load(Ordering::Relaxed));
        d
    }

    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|h| !h.is_finished())
    }

    pub fn take_error(&self) -> Option<CaptureError> {
        take_error(&self.error)
    }

    pub fn diagnostics(&self) -> Diagnostics {
        self.diag.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl Drop for WgcCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A running capture of one monitor.
struct Session {
    d3d: D3d,
    device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    arrived: Arc<Arrived>,
    arrived_token: i64,
    /// `HMONITOR` as an integer, as in `win_dxgi`.
    monitor: isize,
    size: SizeInt32,
}

impl Session {
    fn open(
        monitor_index: Option<u32>,
        reuse: Option<&D3d>,
        fps: u32,
    ) -> Result<Self, CaptureError> {
        let (adapter, _, monitor) = find_output(monitor_index).map_err(open_err)?;
        let d3d = device_for(&adapter, reuse).map_err(open_err)?;
        let dxgi: IDXGIDevice = d3d.device.cast().map_err(win("IDXGIDevice cast"))?;
        // SAFETY: a live DXGI device.
        let device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|i| i.cast())
            .map_err(win("CreateDirect3D11DeviceFromDXGIDevice"))?;
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(win("IGraphicsCaptureItemInterop"))?;
        // SAFETY: `monitor` comes from DXGI for a live output.
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForMonitor(HMONITOR(monitor as *mut _)) }
                .map_err(win("CreateForMonitor"))?;
        let size = item.Size().map_err(win("GraphicsCaptureItem::Size"))?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            BUFFERS,
            size,
        )
        .map_err(win("CreateFreeThreaded"))?;
        // The free-threaded pool raises the event on a system thread.
        let arrived = Arc::new(Arrived::default());
        let a = Arc::clone(&arrived);
        let arrived_token = pool
            .FrameArrived(&TypedEventHandler::new(move |_, _| {
                a.notify();
                Ok(())
            }))
            .map_err(win("FrameArrived"))?;
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(win("CreateCaptureSession"))?;
        if let Err(e) = session.SetIsCursorCaptureEnabled(true) {
            log::warn!("wgc: pointer capture: {e}");
        }
        if let Err(e) = session.SetIsBorderRequired(false) {
            log::info!("wgc: the capture border stays on: {e}");
        }
        // Updates at twice the frame rate: every slot gets a fresh image,
        // and the compositor skips the rest. 100 ns units.
        let interval = TimeSpan {
            Duration: 10_000_000 / (2 * i64::from(fps)),
        };
        if let Err(e) = session.SetMinUpdateInterval(interval) {
            log::info!("wgc: no update interval cap: {e}");
        }
        session.StartCapture().map_err(win("StartCapture"))?;
        log::info!("wgc: capturing a {}x{} monitor", size.Width, size.Height);
        Ok(Self {
            d3d,
            device,
            pool,
            session,
            arrived,
            arrived_token,
            monitor,
            size,
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.arrived_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// The D3D11 texture of a frame.
fn frame_texture(f: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D, CaptureError> {
    let access: IDirect3DDxgiInterfaceAccess = f
        .Surface()
        .and_then(|s| s.cast())
        .map_err(win("Direct3D11CaptureFrame::Surface"))?;
    // SAFETY: the surface of a live frame.
    unsafe { access.GetInterface() }.map_err(win("IDirect3DDxgiInterfaceAccess"))
}

fn run_loop(
    mut s: Session,
    monitor_index: Option<u32>,
    fps: u32,
    sender: &Sender<CapturedFrame>,
    stop: &AtomicBool,
    gpu: &AtomicBool,
    diag: &Mutex<Diagnostics>,
) -> Result<(), CaptureError> {
    // As in `win_dxgi`: a copy of the consumer's pacer, so frames that the
    // consumer would drop cost no copy.
    let mut pacer = FramePacer::new(fps);
    let mut latest: Option<Direct3D11CaptureFrame> = None;
    let mut textures = TexturePool::default();
    let mut staging: Option<(u32, u32, ID3D11Texture2D)> = None;
    let mut pool: Vec<Arc<Vec<u8>>> = Vec::new();
    let no_pointer = Cursor::default();
    let mut full_slot: Option<u64> = None;
    let mut next_monitor_check = Instant::now() + MONITOR_CHECK;
    let mut last_fg = foreground_monitor();

    while !stop.load(Ordering::Relaxed) {
        // "active": follow the focused window to another monitor.
        if monitor_index.is_none() && Instant::now() >= next_monitor_check {
            next_monitor_check = Instant::now() + MONITOR_CHECK;
            let fg = foreground_monitor();
            if fg.is_some() && fg != last_fg {
                last_fg = fg;
                if fg != Some(s.monitor) {
                    match Session::open(None, Some(&s.d3d), fps) {
                        Ok(n) if n.monitor != s.monitor => {
                            log::info!(
                                "wgc: the focused window moved to another monitor; capture follows"
                            );
                            latest = None;
                            s = n;
                            textures = TexturePool::default();
                            staging = None;
                            continue;
                        }
                        Ok(_) => {}
                        Err(e) => log::debug!("wgc: monitor switch: {e}"),
                    }
                }
            }
        }

        // Keep only the newest frame; the older ones go back to the pool.
        while let Ok(f) = s.pool.TryGetNextFrame() {
            if let Some(old) = latest.replace(f) {
                let _ = old.Close();
            }
        }

        let now = monotonic_ns();
        if latest.is_none() {
            s.arrived.wait(FRAME_WAIT);
            continue;
        }
        if sender.is_full() {
            // The consumer is behind: keep the image for a later slot, and
            // count the slot once.
            if let Some(slot) = pacer.slot_for(now)
                && full_slot != Some(slot)
            {
                full_slot = Some(slot);
                if let Ok(mut d) = diag.lock() {
                    d.dropped += 1;
                    d.channel_full += 1;
                }
            }
            thread::sleep(POLL);
            continue;
        }
        if pacer.slot_for(now).is_none() {
            // The next slot takes a frame from its midpoint on.
            let at = pacer.last_slot().map_or(now, |l| {
                pacer.slot_ns(l + 1).saturating_sub(pacer.period_ns() / 2)
            });
            thread::sleep(Duration::from_nanos(
                at.saturating_sub(now).clamp(500_000, 20_000_000),
            ));
            continue;
        }

        // Sent frames are not resent: the consumer repeats the last frame
        // in slots without a new one.
        let Some(frame) = latest.take() else {
            continue;
        };
        let size = frame.ContentSize().map_err(win("ContentSize"))?;
        if (size.Width, size.Height) != (s.size.Width, s.size.Height) {
            // The monitor changed its mode: new buffers, next frame.
            let _ = frame.Close();
            log::info!("wgc: monitor size now {}x{}", size.Width, size.Height);
            s.pool
                .Recreate(
                    &s.device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    BUFFERS,
                    size,
                )
                .map_err(win("Recreate"))?;
            s.size = size;
            continue;
        }
        let tex = frame_texture(&frame)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: a live texture.
        unsafe { tex.GetDesc(&mut desc) };
        let wh = (desc.Width, desc.Height);
        let d = &s.d3d;
        let data = if gpu.load(Ordering::Relaxed) {
            textures.take(&d.device, wh)?.map(|(texture, hold)| {
                // SAFETY: same size and format, both on `d.device`.
                unsafe { d.context.CopyResource(&texture, &tex) };
                FrameData::D3d11 { texture, hold }
            })
        } else {
            if staging.as_ref().is_none_or(|(w, h, _)| (*w, *h) != wh) {
                staging = Some((wh.0, wh.1, make_texture(&d.device, wh.0, wh.1, false)?));
            }
            let st = &staging.as_ref().expect("set above").2;
            // SAFETY: same size and format, both on `d.device`.
            unsafe { d.context.CopyResource(st, &tex) };
            Some(cpu_frame(&d.context, st, wh, &no_pointer, &mut pool)?)
        };
        drop(tex);
        let _ = frame.Close();
        // A frame that finds no room is lost; the next update replaces it.
        if !deliver(data, wh, (now, &mut pacer), sender, diag, &mut false) {
            return Ok(());
        }
    }
    Ok(())
}
