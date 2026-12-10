//! A small stderr logger for the `log` crate.
//!
//! `REVRY_LOG` sets the level (`error`, `warn`, `info`, `debug`, `trace`).
//! The default is `info`. Records from other crates show only from `warn`
//! up: zbus logs each D-Bus call of the tray at `info`.

use log::{LevelFilter, Log, Metadata, Record};

struct Stderr;

impl Log for Stderr {
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        let max = if m.target().starts_with("revry") {
            log::max_level()
        } else {
            log::max_level().min(LevelFilter::Warn)
        };
        m.level() <= max
    }

    fn log(&self, r: &Record<'_>) {
        if self.enabled(r.metadata()) {
            eprintln!("revry-daemon: {} {}: {}", r.level(), r.target(), r.args());
        }
    }

    fn flush(&self) {}
}

/// Install the logger. A second call does nothing.
pub fn init() {
    let level = std::env::var("REVRY_LOG")
        .ok()
        .and_then(|v| v.parse::<LevelFilter>().ok())
        .unwrap_or(LevelFilter::Info);
    if log::set_logger(&Stderr).is_ok() {
        log::set_max_level(level);
    }
}
