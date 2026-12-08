//! Monitor choice from `capture.monitor`.

/// Zero-based index of a monitor number from 1. `active` (and any text
/// that is not a number from 1) gives `None`.
pub fn parse_index(monitor: &str) -> Option<usize> {
    monitor
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
}

/// The area of the monitor `index` in X11 root coordinates, from RandR.
pub fn x11_region(index: usize) -> Option<revry_capture::x11::Region> {
    use x11rb::connection::Connection;
    use x11rb::protocol::randr::ConnectionExt;

    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots[screen].root;
    let monitors = conn.randr_get_monitors(root, true).ok()?.reply().ok()?;
    let m = monitors.monitors.get(index)?;
    Some(revry_capture::x11::Region {
        x: m.x,
        y: m.y,
        width: m.width,
        height: m.height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_monitor_numbers() {
        assert_eq!(parse_index("1"), Some(0));
        assert_eq!(parse_index("2"), Some(1));
        assert_eq!(parse_index("active"), None);
        assert_eq!(parse_index("0"), None);
        assert_eq!(parse_index(""), None);
    }
}
