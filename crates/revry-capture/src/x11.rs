//! X11 capture with MIT-SHM (`ShmGetImage` into a memfd segment).

use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, TrySendError};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ImageFormat, Window};
use x11rb::rust_connection::RustConnection;

use crate::CaptureError;
use crate::diagnostics::{BackendKind, BufferDataType, CapturePath, Diagnostics, PathDecision};
use crate::frame::{CapturedFrame, FrameData, drm, monotonic_ns};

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
    region: Region,
    format: u32,
    stride: u32,
}

fn x11_err(e: impl std::fmt::Display) -> CaptureError {
    CaptureError::X11(e.to_string())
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
    let full = Region {
        x: 0,
        y: 0,
        width: screen.width_in_pixels,
        height: screen.height_in_pixels,
    };
    let region = clamp_region(region.unwrap_or(full), full.width, full.height)
        .ok_or_else(|| CaptureError::X11("capture region is outside the screen".into()))?;
    let stride = image_stride(
        u32::from(region.width),
        u32::from(pixmap.bits_per_pixel),
        u32::from(pixmap.scanline_pad),
    )
    .ok_or_else(|| CaptureError::X11("bad scanline pad".into()))?;
    Ok(Target {
        root: screen.root,
        region,
        format,
        stride,
    })
}

/// X11 capture backend.
pub struct X11Capture {
    fps: u32,
    region: Option<Region>,
    diagnostics: Arc<Mutex<Diagnostics>>,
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

    /// Connects to `$DISPLAY`, attaches the SHM segment and starts the
    /// capture thread.
    pub fn start(&mut self, frames: Sender<CapturedFrame>) -> Result<(), CaptureError> {
        if self.thread.is_some() {
            return Err(CaptureError::AlreadyRunning);
        }
        let (conn, screen_num) = x11rb::connect(None).map_err(x11_err)?;
        let target = probe(&conn, screen_num, self.region)?;
        let len = target.stride as usize * usize::from(target.region.height);
        let (mapping, fd) = Mapping::new(len).map_err(CaptureError::Io)?;
        let seg = conn.generate_id().map_err(x11_err)?;
        // The server writes into the segment, so it is not read-only.
        conn.shm_attach_fd(seg, fd, false)
            .map_err(x11_err)?
            .check()
            .map_err(x11_err)?;

        if let Ok(mut d) = self.diagnostics.lock() {
            d.set_format(
                None,
                Some(target.format),
                u32::from(target.region.width),
                u32::from(target.region.height),
                None,
            );
            log::info!("X11 capture: {}", d.summary());
        }
        self.stop.store(false, Ordering::Relaxed);
        let stop = self.stop.clone();
        let diag = self.diagnostics.clone();
        let interval = Duration::from_secs(1) / self.fps;
        let thread = std::thread::Builder::new()
            .name("revry-capture-x11".into())
            .spawn(move || {
                capture_loop(
                    &conn, seg, &mapping, &target, interval, &frames, &stop, &diag,
                );
                let _ = conn.shm_detach(seg).map(|c| c.ignore_error());
                let _ = conn.flush();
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

#[allow(clippy::too_many_arguments)]
fn capture_loop(
    conn: &RustConnection,
    seg: shm::Seg,
    mapping: &Mapping,
    target: &Target,
    interval: Duration,
    frames: &Sender<CapturedFrame>,
    stop: &AtomicBool,
    diag: &Mutex<Diagnostics>,
) {
    let r = target.region;
    let shm_decision = PathDecision {
        path: CapturePath::Shm,
        reason: "X11 MIT-SHM",
    };
    let mut deadline = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let (sleep, next) = pace(deadline, Instant::now(), interval);
        std::thread::sleep(sleep);
        deadline = next;

        let reply = conn
            .shm_get_image(
                target.root,
                r.x,
                r.y,
                r.width,
                r.height,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                seg,
                0,
            )
            .map_err(x11_err)
            .and_then(|c| c.reply().map_err(x11_err));
        if let Err(e) = reply {
            log::error!("ShmGetImage failed, X11 capture stops: {e}");
            return;
        }
        let pts_ns = monotonic_ns();
        let frame = CapturedFrame {
            width: u32::from(r.width),
            height: u32::from(r.height),
            format: target.format,
            spa_format: None,
            pts_ns,
            data: FrameData::Shm {
                bytes: mapping.bytes().to_vec(),
                stride: target.stride,
            },
        };
        let size = mapping.len as u32;
        let sent = frames.try_send(frame);
        if let Ok(mut d) = diag.lock() {
            if d.record_buffer(BufferDataType::MemFd, shm_decision, size) {
                log::info!("X11 buffer: {}", d.summary());
            }
            match sent {
                Ok(()) => d.frames += 1,
                Err(TrySendError::Full(_)) => d.dropped += 1,
                Err(TrySendError::Disconnected(_)) => return,
            }
        }
    }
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
}
