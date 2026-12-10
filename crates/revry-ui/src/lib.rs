//! Revry GUI: the clip library, the player, the daemon status, the
//! first-launch wizard, the settings and the upload.
//!
//! The UI is a separate process. It reads and writes
//! `config.toml`, polls the daemon with `Status` over IPC and keeps its own
//! preferences in `ui.toml`.

pub mod assets;
pub mod cloud;
pub mod daemon;
pub mod edit;
pub mod fonts;
pub mod library;
pub mod media;
pub mod prefs;
pub mod pwapps;
pub mod running;
pub mod setup;
pub mod thumbs;
pub mod tokens;
pub mod ui;
pub mod update;

pub use ui::{AppOptions, RevryApp, run};
