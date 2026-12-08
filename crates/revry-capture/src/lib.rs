//! Revry capture.
//!
//! Linux backends:
//! - Wayland: xdg-desktop-portal ScreenCast and a PipeWire stream. The
//!   stream offers DMA-BUF and SHM (MemFd/MemPtr) formats and falls back to
//!   SHM when DMA-BUF is not usable. See [`diagnostics::select_path`].
//! - X11: MIT-SHM `ShmGetImage` of the root window.
//!
//! Frames go to the consumer over a `crossbeam_channel` sender. Use a
//! bounded channel: when it is full, the backend drops the frame and does
//! not block.

pub mod backend;
pub mod diagnostics;
pub mod frame;
#[cfg(target_os = "linux")]
pub mod pw_params;
#[cfg(target_os = "linux")]
pub mod token;
#[cfg(target_os = "linux")]
pub mod wayland;
#[cfg(target_os = "linux")]
pub mod x11;

pub use diagnostics::{BackendKind, Diagnostics};
pub use frame::{CapturedFrame, FrameData};

use std::fmt;

/// Capture errors.
#[derive(Debug)]
pub enum CaptureError {
    /// No usable backend in this session.
    NoBackend(&'static str),
    /// The ScreenCast portal failed or the user cancelled the dialog.
    Portal(String),
    /// PipeWire failed.
    PipeWire(String),
    /// The X server failed.
    X11(String),
    /// `start` was called twice.
    AlreadyRunning,
    Io(std::io::Error),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBackend(why) => write!(f, "no capture backend: {why}"),
            Self::Portal(e) => write!(f, "ScreenCast portal: {e}"),
            Self::PipeWire(e) => write!(f, "PipeWire: {e}"),
            Self::X11(e) => write!(f, "X11: {e}"),
            Self::AlreadyRunning => write!(f, "capture is already running"),
            Self::Io(e) => write!(f, "I/O: {e}"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// Capture settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureConfig {
    /// Frame rate of the X11 backend. The Wayland rate comes from the
    /// compositor.
    pub x11_fps: u32,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self { x11_fps: 60 }
    }
}

/// A capture backend.
#[cfg(target_os = "linux")]
pub enum CaptureSource {
    Wayland(wayland::WaylandCapture),
    X11(x11::X11Capture),
}

#[cfg(target_os = "linux")]
impl CaptureSource {
    /// Picks the backend: Wayland if `WAYLAND_DISPLAY` is set and the
    /// portal answers, else X11 if `DISPLAY` is set, else an error.
    pub fn detect(config: CaptureConfig) -> Result<Self, CaptureError> {
        let wayland = backend::env_set("WAYLAND_DISPLAY");
        let portal = wayland && wayland::portal_available();
        let x11 = backend::env_set("DISPLAY");
        Ok(match backend::choose_backend(wayland, portal, x11)? {
            BackendKind::Wayland => Self::Wayland(wayland::WaylandCapture::new()),
            BackendKind::X11 => Self::X11(x11::X11Capture::new(config.x11_fps, None)),
            BackendKind::None => unreachable!("choose_backend never returns None"),
        })
    }

    pub fn kind(&self) -> BackendKind {
        match self {
            Self::Wayland(_) => BackendKind::Wayland,
            Self::X11(_) => BackendKind::X11,
        }
    }

    /// Starts the capture. Frames go to `sender` until `stop`.
    pub fn start(
        &mut self,
        sender: crossbeam_channel::Sender<CapturedFrame>,
    ) -> Result<(), CaptureError> {
        match self {
            Self::Wayland(c) => c.start(sender),
            Self::X11(c) => c.start(sender),
        }
    }

    /// Stops the capture and joins the backend thread.
    pub fn stop(&mut self) {
        match self {
            Self::Wayland(c) => c.stop(),
            Self::X11(c) => c.stop(),
        }
    }

    /// A snapshot of the diagnostics.
    pub fn diagnostics(&self) -> Diagnostics {
        match self {
            Self::Wayland(c) => c.diagnostics(),
            Self::X11(c) => c.diagnostics(),
        }
    }

    /// The consumer calls this when it cannot import a DMA-BUF frame. The
    /// Wayland stream then renegotiates to SHM. X11 ignores it.
    pub fn report_dmabuf_import_failure(&self) {
        if let Self::Wayland(c) = self {
            c.report_dmabuf_import_failure();
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for CaptureSource {
    fn drop(&mut self) {
        self.stop();
    }
}
