//! Managed `rclone` bridge for opt-in clip upload.
//!
//! Revry owns an rclone config file and never reads the user's global one.
//! The `share` module sends a clip to an anonymous link host over HTTPS.
//! Every rclone call has stdin set to null, so it cannot wait for input.

mod error;
mod nas;
mod oauth;
mod rclone;
mod share;
mod upload;

pub use error::CloudError;
pub use nas::{NasForm, NasKind, NasSecret};
pub use oauth::{OAuthCredentials, OAuthProvider, Question};
pub use rclone::{Rclone, config_path, locate_rclone, remote_label};
pub use share::{Expiry, ShareHost, ShareHosts, share};
pub use upload::{Progress, parse_progress_line};
