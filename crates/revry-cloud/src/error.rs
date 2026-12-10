use std::fmt;
use std::io;

/// Errors of the cloud bridge. Messages never hold tokens, secrets or arguments.
#[derive(Debug)]
pub enum CloudError {
    /// No `rclone` in `PATH` or next to the binary.
    RcloneNotFound,
    /// Google Drive needs a client ID and secret from the user or the app.
    DriveCredentialsRequired,
    /// A process or file error.
    Io(io::Error),
    /// `rclone` exited with an error.
    Rclone { code: Option<i32>, message: String },
    /// `rclone` printed output that Revry cannot read.
    Parse(String),
    /// The OAuth flow failed or needs an unsupported step.
    OAuth(String),
    /// A call ran longer than its limit. The process is killed.
    Timeout(&'static str),
    /// A link upload failed: network, host answer or file.
    Share(String),
    /// The caller cancelled an upload. The process is killed.
    Cancelled,
}

impl fmt::Display for CloudError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RcloneNotFound => write!(f, "rclone not found in PATH or next to revry"),
            Self::DriveCredentialsRequired => write!(
                f,
                "Google Drive needs your own OAuth client ID and secret: rclone no longer \
                 ships a shared one. Create them in the Google Cloud console and enter them \
                 in Advanced settings"
            ),
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::Rclone { code, message } => match code {
                Some(c) => write!(f, "rclone failed (exit {c}): {message}"),
                None => write!(f, "rclone failed: {message}"),
            },
            Self::Parse(m) => write!(f, "cannot read rclone output: {m}"),
            Self::OAuth(m) => write!(f, "oauth failed: {m}"),
            Self::Timeout(what) => write!(f, "timeout: {what}"),
            Self::Share(m) => write!(f, "{m}"),
            Self::Cancelled => write!(f, "upload cancelled"),
        }
    }
}

impl std::error::Error for CloudError {}

impl From<io::Error> for CloudError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
