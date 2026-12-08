//! X11 capture with MIT-SHM (`ShmGetImage` into a memfd segment).

use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, TrySendError};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, Window};
use x11rb::rust_connection::RustConnection;

use crate::diagnostics::{BackendKind, BufferDataType, CapturePath, Diagnostics, PathDecision};
use crate::frame::{CapturedFrame, FrameData, drm, monotonic_ns};
use crate::{CaptureError, ErrorSlot, report_error};

/// A screen area in root window coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

/// Maps an X11 visual to a DRM fourcc. Only 32 bits per pixel with 8-bit
/// channels is supported.
pub fn x11_pixel_format(
    depth: u8,
    bits_per_pixel: u8,
    red: u32,
    green: u32,
    blue: u32,
) -> Option<u32> {
    if bits_per_pixel != 32 || green != 0x00ff00 {
        return None;
    }
    match (depth, red, blue) {
        (24, 0xff0000, 0x0000ff) => Some(drm::XRGB8888),
        (32, 0xff0000, 0x0000ff) => Some(drm::ARGB8888),
        (24, 0x0000ff, 0xff0000) => Some(drm::XBGR8888),
        (32, 0x0000ff, 0xff0000) => Some(drm::ABGR8888),
        _ => None,
    }
}

/// Bytes per row of a ZPixmap image, padded to `scanline_pad` bits.
pub fn image_stride(width: u32, bits_per_pixel: u32, scanline_pad: u32) -> Option<u32> {
    if scanline_pad == 0 || !scanline_pad.is_multiple_of(8) {
        return None;
    }
    let bits = width.checked_mul(bits_per_pixel)?;
    let padded = bits.div_ceil(scanline_pad).checked_mul(scanline_pad)?;
    Some(padded / 8)
}

/// Frame pacing. Returns the time to sleep and the next deadline. If the
/// capture is late, it does not try to catch up: the next deadline starts
/// from `now`.
pub fn pace(deadline: Instant, now: Instant, interval: Duration) -> (Duration, Instant) {
    if now >= deadline {
        (Duration::ZERO, now + interval)
    } else {
        (deadline - now, deadline + interval)
    }
}

/// Clamps a region to the root window size. Returns `None` if nothing is left.
pub fn clamp_region(region: Region, root_w: u16, root_h: u16) -> Option<Region> {
    let x0 = i32::from(region.x).max(0);
    let y0 = i32::from(region.y).max(0);
    let x1 = (i32::from(region.x) + i32::from(region.width)).min(i32::from(root_w));
    let y1 = (i32::from(region.y) + i32::from(region.height)).min(i32::from(root_h));
    (x1 > x0 && y1 > y0).then(|| Region {
        x: x0 as i16,
        y: y0 as i16,
        width: (x1 - x0) as u16,
        height: (y1 - y0) as u16,
    })
}

/// The capture area for a root window of `root_w` x `root_h`: the region,
/// or the whole root window, clamped to the root window. Called again after
/// a root size change (RandR), so a region shrinks with the screen.
pub fn capture_region(region: Option<Region>, root_w: u16, root_h: u16) -> Option<Region> {
    let full = Region {
        x: 0,
        y: 0,
        width: root_w,
        height: root_h,
    };
    clamp_region(region.unwrap_or(full), root_w, root_h)
}

/// A shared mapping of a memfd. Unmaps on drop.
struct Mapping {
    ptr: *mut libc::c_void,
    len: usize,
}

impl Mapping {
    /// Creates a memfd of `len` bytes and maps it. Returns the mapping and
    /// the fd (the X server gets the fd).
    fn new(len: usize) -> std::io::Result<(Self, OwnedFd)> {
        // SAFETY: the name is a valid C string. The fd is checked below.
        let raw = unsafe { libc::memfd_create(c"revry-x11-shm".as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `raw` is a fresh fd that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: ftruncate on our own fd.
        if unsafe { libc::ftruncate(raw, len as libc::off_t) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: maps `len` bytes of our memfd. The result is checked.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                raw,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok((Self { ptr, len }, fd))
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping is `len` bytes and lives as long as `self`.
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }
}

// SAFETY: the mapping is plain shared memory with no thread affinity. One
// thread owns it at a time.
unsafe impl Send for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `ptr` and `len` come from a successful mmap.
        unsafe { libc::munmap(self.ptr, self.len) };
    }
}

/// Values found at start that the capture loop needs.
struct Target {
    root: Window,
    /// Root window size at probe time.
    root_size: (u16, u16),
    region: Region,
    format: u32,
    stride: u32,
}

fn x11_err(e: impl std::fmt::Display) -> CaptureError {
    CaptureError::X11(e.to_string())
}

/// The current root window size. `conn.setup()` keeps the size at connect
/// time, so this asks the server.
fn root_size(conn: &RustConnection, root: Window) -> Result<(u16, u16), CaptureError> {
    let g = conn
        .get_geometry(root)
        .map_err(x11_err)?
        .reply()
        .map_err(x11_err)?;
    Ok((g.width, g.height))
}

fn probe(
    conn: &RustConnection,
    screen_num: usize,
    region: Option<Region>,
) -> Result<Target, CaptureError> {
    if conn
        .extension_information(shm::X11_EXTENSION_NAME)
        .map_err(x11_err)?
        .is_none()
    {
        return Err(CaptureError::X11(
            "the X server has no MIT-SHM extension".into(),
        ));
    }
    let version = conn
        .shm_query_version()
        .map_err(x11_err)?
        .reply()
        .map_err(x11_err)?;
    log::debug!(
        "MIT-SHM {}.{}",
        version.major_version,
        version.minor_version
    );

    let setup = conn.setup();
    let screen = &setup.roots[screen_num];
    let depth = screen.root_depth;
    let visual = screen
        .allowed_depths
        .iter()
        .flat_map(|d| d.visuals.iter())
        .find(|v| v.visual_id == screen.root_visual)
        .ok_or_else(|| CaptureError::X11("root visual not found".into()))?;
    let pixmap = setup
        .pixmap_formats
        .iter()
        .find(|f| f.depth == depth)
        .ok_or_else(|| CaptureError::X11(format!("no pixmap format for depth {depth}")))?;
    let format = x11_pixel_format(
        depth,
        pixmap.bits_per_pixel,
        visual.red_mask,
        visual.green_mask,
        visual.blue_mask,
    )
    .ok_or_else(|| {
        CaptureError::X11(format!(
            "unsupported root visual: depth {depth}, {} bpp",
            pixmap.bits_per_pixel
        ))
    })?;
    let (root_w, root_h) = root_size(conn, screen.root)?;
    let region = capture_region(region, root_w, root_h)
        .ok_or_else(|| CaptureError::X11("capture region is outside the screen".into()))?;
    let stride = image_stride(
        u32::from(region.width),
        u32::from(pixmap.bits_per_pixel),
        u32::from(pixmap.scanline_pad),
    )
    .ok_or_else(|| CaptureError::X11("bad scanline pad".into()))?;
    Ok(Target {
        root: screen.root,
        root_size: (root_w, root_h),
        region,
        format,
        stride,
    })
}

/// An SHM segment attached to the X server, and the target it fits.
struct Session {
    target: Target,
    mapping: Mapping,
    seg: shm::Seg,
}

impl Session {
    /// Probes the screen, makes a segment for the region and attaches it.
    fn attach(
        conn: &RustConnection,
        screen_num: usize,
        region: Option<Region>,
        diag: &Mutex<Diagnostics>,
    ) -> Result<Self, CaptureError> {
        let target = probe(conn, screen_num, region)?;
        let len = target.stride as usize * usize::from(target.region.height);
        let (mapping, fd) = Mapping::new(len).map_err(CaptureError::Io)?;
        let seg = conn.generate_id().map_err(x11_err)?;
        // The server writes into the segment, so it is not read-only.
        conn.shm_attach_fd(seg, fd, false)
            .map_err(x11_err)?
            .check()
            .map_err(x11_err)?;
        if let Ok(mut d) = diag.lock() {
            d.set_format(
                None,
                Some(target.format),
                u32::from(target.region.width),
                u32::from(target.region.height),
                None,
            );
            log::info!("X11 capture: {}", d.summary());
        }
        Ok(Self {
            target,
            mapping,
            seg,
        })
    }

    fn detach(&self, conn: &RustConnection) {
        let _ = conn.shm_detach(self.seg).map(|c| c.ignore_error());
        let _ = conn.flush();
    }

    /// Detaches this segment and attaches a new one for the current screen.
    fn reattach(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        region: Option<Region>,
        diag: &Mutex<Diagnostics>,
    ) -> Result<(), CaptureError> {
        self.detach(conn);
        *self = Self::attach(conn, screen_num, region, diag)?;
        Ok(())
    }

    fn grab(&self, conn: &RustConnection) -> Result<(), CaptureError> {
        let r = self.target.region;
        conn.shm_get_image(
            self.target.root,
            r.x,
            r.y,
            r.width,
            r.height,
            !0,
            ImageFormat::Z_PIXMAP.into(),
            self.seg,
            0,
        )
        .map_err(x11_err)?
        .reply()
        .map_err(x11_err)?;
        Ok(())
    }
}

/// X11 capture backend.
pub struct X11Capture {
    fps: u32,
    region: Option<Region>,
    diagnostics: Arc<Mutex<Diagnostics>>,
    error: ErrorSlot,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl X11Capture {
    /// `region` `None` captures the whole root window.
    pub fn new(fps: u32, region: Option<Region>) -> Self {
        let diag = Diagnostics {
            backend: BackendKind::X11,
            ..Default::default()
        };
        Self {
            fps: fps.max(1),
            region,
            diagnostics: Arc::new(Mutex::new(diag)),
            error: ErrorSlot::default(),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        }
    }

    pub fn diagnostics(&self) -> Diagnostics {
        self.diagnostics
            .lock()
            .map(|d| d.clone())
            .unwrap_or_default()
    }

    /// `true` while the capture thread runs.
    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// The error that stopped the capture thread, if it stopped by itself.
    pub fn take_error(&self) -> Option<CaptureError> {
        crate::take_error(&self.error)
    }

    /// Connects to `$DISPLAY`, attaches the SHM segment and starts the
    /// capture thread.
    pub fn start(&mut self, frames: Sender<CapturedFrame>) -> Result<(), CaptureError> {
        if self.is_running() {
            return Err(CaptureError::AlreadyRunning);
        }
        // A thread that stopped by itself: join it.
        self.stop();
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let (conn, screen_num) = x11rb::connect(None).map_err(x11_err)?;
        let session = Session::attach(&conn, screen_num, self.region, &self.diagnostics)?;
        self.stop.store(false, Ordering::Relaxed);
        let stop = self.stop.clone();
        let diag = self.diagnostics.clone();
        let error = self.error.clone();
        let region = self.region;
        let fps = self.fps;
        let thread = std::thread::Builder::new()
            .name("revry-capture-x11".into())
            .spawn(move || {
                let mut session = session;
                let res = capture_loop(
                    &conn,
                    screen_num,
                    region,
                    &mut session,
                    fps,
                    &frames,
                    &stop,
                    &diag,
                );
                session.detach(&conn);
                if let Err(e) = res {
                    report_error(&error, e);
                }
            })
            .map_err(CaptureError::Io)?;
        self.thread = Some(thread);
        Ok(())
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Runs until `stop`, until the consumer drops the channel (both `Ok`), or
/// until an error that a new SHM segment does not fix.
#[allow(clippy::too_many_arguments)]
fn capture_loop(
    conn: &RustConnection,
    screen_num: usize,
    region: Option<Region>,
    session: &mut Session,
    fps: u32,
    frames: &Sender<CapturedFrame>,
    stop: &AtomicBool,
    diag: &Mutex<Diagnostics>,
) -> Result<(), CaptureError> {
    let shm_decision = PathDecision {
        path: CapturePath::Shm,
        reason: "X11 MIT-SHM",
    };
    let interval = Duration::from_secs(1) / fps;
    let mut deadline = Instant::now();
    let mut count: u32 = 0;
    while !stop.load(Ordering::Relaxed) {
        let (sleep, next) = pace(deadline, Instant::now(), interval);
        std::thread::sleep(sleep);
        deadline = next;

        // About once a second, look for a root size change (RandR). A
        // larger screen gives no ShmGetImage error, so only this check
        // finds it.
        if count.is_multiple_of(fps) {
            let now = root_size(conn, session.target.root)?;
            if now != session.target.root_size {
                log::info!(
                    "X11 root size changed from {:?} to {now:?}; attaching a new segment",
                    session.target.root_size
                );
                session.reattach(conn, screen_num, region, diag)?;
            }
        }
        count = count.wrapping_add(1);

        if let Err(e) = session.grab(conn) {
            // A smaller screen makes the region invalid. Probe again,
            // attach a new segment and retry once.
            log::warn!("ShmGetImage failed ({e}); attaching a new segment");
            session.reattach(conn, screen_num, region, diag)?;
            session.grab(conn)?;
        }
        let t = &session.target;
        let frame = CapturedFrame {
            width: u32::from(t.region.width),
            height: u32::from(t.region.height),
            format: t.format,
            spa_format: None,
            pts_ns: monotonic_ns(),
            data: FrameData::Shm {
                bytes: session.mapping.bytes().to_vec(),
                stride: t.stride,
            },
        };
        let size = session.mapping.len as u32;
        let sent = frames.try_send(frame);
        if let Ok(mut d) = diag.lock() {
            if d.record_buffer(BufferDataType::MemFd, shm_decision, size) {
                log::info!("X11 buffer: {}", d.summary());
            }
            match sent {
                Ok(()) => d.frames += 1,
                Err(TrySendError::Full(_)) => d.dropped += 1,
                Err(TrySendError::Disconnected(_)) => return Ok(()),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_formats() {
        assert_eq!(
            x11_pixel_format(24, 32, 0xff0000, 0xff00, 0xff),
            Some(drm::XRGB8888)
        );
        assert_eq!(
            x11_pixel_format(32, 32, 0xff0000, 0xff00, 0xff),
            Some(drm::ARGB8888)
        );
        assert_eq!(
            x11_pixel_format(24, 32, 0xff, 0xff00, 0xff0000),
            Some(drm::XBGR8888)
        );
        assert_eq!(x11_pixel_format(16, 16, 0xf800, 0x07e0, 0x1f), None);
        assert_eq!(x11_pixel_format(30, 32, 0x3ff00000, 0xffc00, 0x3ff), None);
    }

    #[test]
    fn stride() {
        assert_eq!(image_stride(1920, 32, 32), Some(7680));
        assert_eq!(image_stride(3, 24, 32), Some(12));
        assert_eq!(image_stride(1, 32, 0), None);
        assert_eq!(image_stride(u32::MAX, 32, 32), None);
    }

    #[test]
    fn pacing() {
        let t0 = Instant::now();
        let iv = Duration::from_millis(16);
        let (sleep, next) = pace(t0 + iv, t0, iv);
        assert_eq!(sleep, iv);
        assert_eq!(next, t0 + iv * 2);
        let late = t0 + iv * 5;
        let (sleep, next) = pace(t0, late, iv);
        assert_eq!(sleep, Duration::ZERO);
        assert_eq!(next, late + iv);
    }

    #[test]
    fn region_clamp() {
        let r = Region {
            x: -10,
            y: 0,
            width: 100,
            height: 50,
        };
        assert_eq!(
            clamp_region(r, 80, 40),
            Some(Region {
                x: 0,
                y: 0,
                width: 80,
                height: 40
            })
        );
        let out = Region {
            x: 200,
            y: 0,
            width: 10,
            height: 10,
        };
        assert_eq!(clamp_region(out, 100, 100), None);
    }

    #[test]
    fn region_follows_root_resize() {
        // Whole screen: the region is the new root size.
        let r = capture_region(None, 1280, 720).unwrap();
        assert_eq!((r.width, r.height), (1280, 720));
        // A region on a 1920x1080 screen after a change to 1280x720.
        let region = Region {
            x: 1000,
            y: 600,
            width: 800,
            height: 400,
        };
        assert_eq!(
            capture_region(Some(region), 1280, 720),
            Some(Region {
                x: 1000,
                y: 600,
                width: 280,
                height: 120
            })
        );
        // The region is now outside the screen: an error for the owner.
        let gone = Region {
            x: 1500,
            y: 0,
            width: 100,
            height: 100,
        };
        assert_eq!(capture_region(Some(gone), 1280, 720), None);
    }
}
