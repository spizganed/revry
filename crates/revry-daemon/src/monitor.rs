//! Monitor choice from `capture.monitor`.

use revry_capture::x11::MonitorSelect;

/// Zero-based index of a monitor number from 1. `active` (and any text
/// that is not a number from 1) gives `None`.
pub fn parse_index(monitor: &str) -> Option<usize> {
    monitor
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
}

/// Maps `capture.monitor` to an X11 monitor selection (`Index` for 1-based
/// numbers, `Active` for `"active"` or any other text).
pub fn parse_select(monitor: &str) -> MonitorSelect {
    match parse_index(monitor) {
        Some(i) => MonitorSelect::Index(i),
        None => MonitorSelect::Active,
    }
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

    #[test]
    fn parses_monitor_select() {
        assert_eq!(parse_select("1"), MonitorSelect::Index(0));
        assert_eq!(parse_select("2"), MonitorSelect::Index(1));
        assert_eq!(parse_select("active"), MonitorSelect::Active);
        assert_eq!(parse_select("0"), MonitorSelect::Active);
    }
}
