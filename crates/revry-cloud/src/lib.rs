//! Managed `rclone` bridge for opt-in clip upload.
//!
//! Revry owns an rclone config file and never reads the user's global one.
//! Every rclone call has stdin set to null, so it cannot wait for input.
//! See `docs/design/cloud.md`.

mod error;
mod nas;
mod oauth;
mod rclone;
mod upload;

pub use error::CloudError;
pub use nas::{NasForm, NasKind, NasSecret};
pub use oauth::{OAuthCredentials, OAuthProvider, Question};
pub use rclone::{Rclone, config_path, locate_rclone, remote_label};
pub use upload::{Progress, parse_progress_line};
