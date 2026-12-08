//! Backend choice.

use crate::CaptureError;
use crate::diagnostics::BackendKind;

/// Picks the backend from the session environment.
///
/// Wayland wins if `WAYLAND_DISPLAY` is set and the ScreenCast portal
/// answers. Else X11 wins if `DISPLAY` is set (this includes XWayland when
/// no portal exists). Else there is no backend.
pub fn choose_backend(
    wayland_display: bool,
    portal_available: bool,
    x11_display: bool,
) -> Result<BackendKind, CaptureError> {
    if wayland_display && portal_available {
        Ok(BackendKind::Wayland)
    } else if x11_display {
        Ok(BackendKind::X11)
    } else if wayland_display {
        Err(CaptureError::NoBackend(
            "WAYLAND_DISPLAY is set but the ScreenCast portal is not available, and DISPLAY is not set",
        ))
    } else {
        Err(CaptureError::NoBackend(
            "neither WAYLAND_DISPLAY nor DISPLAY is set",
        ))
    }
}

/// Returns `true` if the environment variable is set and not empty.
pub fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_with_portal() {
        assert_eq!(
            choose_backend(true, true, true).unwrap(),
            BackendKind::Wayland
        );
        assert_eq!(
            choose_backend(true, true, false).unwrap(),
            BackendKind::Wayland
        );
    }

    #[test]
    fn x11_when_no_portal_or_no_wayland() {
        assert_eq!(choose_backend(true, false, true).unwrap(), BackendKind::X11);
        assert_eq!(
            choose_backend(false, false, true).unwrap(),
            BackendKind::X11
        );
        assert_eq!(choose_backend(false, true, true).unwrap(), BackendKind::X11);
    }

    #[test]
    fn error_when_nothing() {
        assert!(choose_backend(true, false, false).is_err());
        assert!(choose_backend(false, false, false).is_err());
        assert!(choose_backend(false, true, false).is_err());
    }
}
