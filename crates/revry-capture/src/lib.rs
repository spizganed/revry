//! Revry capture.
//!
//! Linux backends:
//! - Wayland: xdg-desktop-portal ScreenCast and a PipeWire stream. The
//!   stream offers DMA-BUF formats with the modifiers that the consumer can
//!   import ([`DmaBufFormats`]), and SHM (MemFd/MemPtr) formats. When an
//!   import fails, the consumer reports the modifier and the stream
//!   negotiates again without it. See [`diagnostics::select_path`].
//! - X11: MIT-SHM `ShmGetImage` of the root window.
//!
//! Frames go to the consumer over a `crossbeam_channel` sender. Use a
//! bounded channel: when it is full, the backend drops the frame and does
//! not block.
//!
//! When a backend thread stops by itself (an error), it drops the sender,
//! so the consumer sees a disconnected channel. The owner then gets the
//! cause from [`CaptureSource::take_error`] and can call `start` again.

pub mod backend;
pub mod diagnostics;
pub mod formats;
pub mod frame;
pub mod pacer;
#[cfg(target_os = "linux")]
pub mod pw_params;
#[cfg(target_os = "linux")]
pub mod token;
#[cfg(target_os = "linux")]
pub mod wayland;
#[cfg(target_os = "linux")]
pub mod x11;

pub use diagnostics::{BackendKind, Diagnostics};
pub use formats::DmaBufFormats;
pub use frame::{BufferHold, CapturedFrame, FrameData};
pub use pacer::FramePacer;

use std::fmt;
use std::sync::{Arc, Mutex};

/// The error of a backend thread that stopped by itself.
pub(crate) type ErrorSlot = Arc<Mutex<Option<CaptureError>>>;

/// Logs `e` and stores it for the owner. A later error does not replace
/// the first one.
pub(crate) fn report_error(slot: &ErrorSlot, e: CaptureError) {
    log::error!("capture stops: {e}");
    let mut g = slot.lock().unwrap_or_else(|p| p.into_inner());
    if g.is_none() {
        *g = Some(e);
    }
}

/// Takes the stored error.
pub(crate) fn take_error(slot: &ErrorSlot) -> Option<CaptureError> {
    slot.lock().unwrap_or_else(|p| p.into_inner()).take()
}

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
    /// Target frame rate. X11 grabs at this rate. The Wayland stream asks
    /// the compositor for this rate as the maximum (`maxFramerate`) and
    /// drops the frames above it (see [`FramePacer`]).
    pub fps: u32,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self { fps: 60 }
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
            BackendKind::Wayland => Self::Wayland(wayland::WaylandCapture::new(config.fps)),
            BackendKind::X11 => Self::X11(x11::X11Capture::new(config.fps, None)),
            BackendKind::None => unreachable!("choose_backend never returns None"),
        })
    }

    pub fn kind(&self) -> BackendKind {
        match self {
            Self::Wayland(_) => BackendKind::Wayland,
            Self::X11(_) => BackendKind::X11,
        }
    }

    /// Starts the capture. Frames go to `sender` until `stop`, or until the
    /// backend stops with an error (see [`CaptureSource::take_error`]).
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

    /// `true` while the backend thread runs.
    pub fn is_running(&self) -> bool {
        match self {
            Self::Wayland(c) => c.is_running(),
            Self::X11(c) => c.is_running(),
        }
    }

    /// The error that stopped the backend thread, if it stopped by itself.
    pub fn take_error(&self) -> Option<CaptureError> {
        match self {
            Self::Wayland(c) => c.take_error(),
            Self::X11(c) => c.take_error(),
        }
    }

    /// A snapshot of the diagnostics.
    pub fn diagnostics(&self) -> Diagnostics {
        match self {
            Self::Wayland(c) => c.diagnostics(),
            Self::X11(c) => c.diagnostics(),
        }
    }

    /// Sets the DMA-BUF formats and modifiers that the consumer can import.
    /// Call before `start`. Without it the Wayland stream is SHM only. X11
    /// ignores it.
    pub fn set_dmabuf_formats(&mut self, formats: DmaBufFormats) {
        if let Self::Wayland(c) = self {
            c.set_dmabuf_formats(formats);
        }
    }

    /// The consumer calls this when it cannot import a DMA-BUF frame with
    /// `modifier` (`None`: with any modifier). The Wayland stream removes
    /// the modifier and negotiates again; with no modifier left it is SHM
    /// only. X11 ignores it.
    pub fn report_dmabuf_failure(&self, modifier: Option<u64>) {
        if let Self::Wayland(c) = self {
            c.report_dmabuf_failure(modifier);
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for CaptureSource {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_slot_keeps_first_error() {
        let slot = ErrorSlot::default();
        assert!(take_error(&slot).is_none());
        report_error(&slot, CaptureError::X11("first".into()));
        report_error(&slot, CaptureError::X11("second".into()));
        assert!(matches!(take_error(&slot), Some(CaptureError::X11(m)) if m == "first"));
        assert!(take_error(&slot).is_none());
    }
}
