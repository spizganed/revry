//! Revry GUI: the clip library, the player and the daemon status.
//!
//! The UI is a separate process (ADR 001). It reads `config.toml` for the
//! clip folder and the hotkey, polls the daemon with `Status` over IPC and
//! keeps its own preferences in `ui.toml`.

pub mod assets;
pub mod daemon;
pub mod edit;
pub mod fonts;
pub mod library;
pub mod media;
pub mod prefs;
pub mod thumbs;
pub mod tokens;
pub mod ui;

pub use ui::{AppOptions, RevryApp, run};
