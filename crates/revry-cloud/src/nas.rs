use std::time::Duration;

use crate::error::CloudError;
use crate::oauth::Question;
use crate::rclone::{Rclone, rclone_error};

/// Home lab remote types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NasKind {
    Sftp,
    WebDav,
    Smb,
    S3,
}

impl NasKind {
    pub const ALL: [Self; 4] = [Self::Sftp, Self::WebDav, Self::Smb, Self::S3];

    /// The name to show in the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Sftp => "SFTP",
            Self::WebDav => "WebDAV",
            Self::Smb => "SMB",
            Self::S3 => "S3",
        }
    }

    pub fn rclone_type(self) -> &'static str {
        match self {
            Self::Sftp => "sftp",
            Self::WebDav => "webdav",
            Self::Smb => "smb",
            Self::S3 => "s3",
        }
    }

    pub fn remote_name(self) -> String {
        format!("revry_{}", self.rclone_type())
    }
}

/// The secret field of the form.
#[derive(Clone)]
pub enum NasSecret {
    /// A password, or the S3 secret key.
    Password(String),
    /// A private key file path (SFTP only).
    KeyFile(String),
}

/// The 4-field form. For S3: `host` is the endpoint, `user` the access key,
/// the secret is the secret key, `path` is the bucket.
#[derive(Clone)]
pub struct NasForm {
    pub kind: NasKind,
    pub host: String,
    pub user: String,
    pub secret: NasSecret,
    pub path: String,
}

impl std::fmt::Debug for NasForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NasForm")
            .field("kind", &self.kind)
            .field("host", &self.host)
            .field("user", &self.user)
            .field("secret", &"<hidden>")
            .field("path", &self.path)
            .finish()
    }
}

impl Rclone {
    /// Create or replace the NAS remote. Passwords go through `rclone obscure`.
    /// Returns the remote name.
    pub fn add_nas(&self, form: &NasForm) -> Result<String, CloudError> {
        let mut params: Vec<String> = Vec::new();
        match form.kind {
            NasKind::Sftp => {
                params.push(format!("host={}", form.host));
                params.push(format!("user={}", form.user));
                match &form.secret {
                    NasSecret::Password(p) => params.push(format!("pass={}", self.obscure(p)?)),
                    NasSecret::KeyFile(k) => params.push(format!("key_file={k}")),
                }
            }
            NasKind::WebDav => {
                params.push(format!("url={}", form.host));
                params.push("vendor=other".into());
                params.push(format!("user={}", form.user));
                params.push(format!("pass={}", self.obscure(password(form)?)?));
            }
            NasKind::Smb => {
                params.push(format!("host={}", form.host));
                params.push(format!("user={}", form.user));
                params.push(format!("pass={}", self.obscure(password(form)?)?));
            }
            NasKind::S3 => {
                // S3 secret keys are stored as plain text by rclone: no obscure.
                params.push("provider=Other".into());
                params.push(format!("endpoint={}", form.host));
                params.push(format!("access_key_id={}", form.user));
                params.push(format!("secret_access_key={}", password(form)?));
            }
        }
        let remote = form.kind.remote_name();
        self.delete_remote(&remote)?;
        let mut args: Vec<&str> = vec!["config", "create", &remote, form.kind.rclone_type()];
        args.extend(params.iter().map(String::as_str));
        args.push("--non-interactive");
        let o = self.run(&args, None, self.command_timeout, "rclone config create")?;
        if o.code != Some(0) {
            return Err(rclone_error(&o));
        }
        let q = Question::parse(&o.stdout)?;
        if !q.error.is_empty() {
            return Err(CloudError::Rclone {
                code: None,
                message: q.error,
            });
        }
        Ok(remote)
    }

    /// Run `rclone lsd remote:path` with a timeout.
    pub fn test_connection(
        &self,
        remote: &str,
        path: &str,
        timeout: Duration,
    ) -> Result<(), CloudError> {
        let target = format!("{remote}:{path}");
        let secs = format!("{}s", timeout.as_secs().max(1));
        let o = self.run(
            &["lsd", &target, "--contimeout", &secs, "--timeout", &secs],
            None,
            timeout + Duration::from_secs(2),
            "connection test",
        )?;
        if o.code == Some(0) {
            Ok(())
        } else {
            Err(rclone_error(&o))
        }
    }
}

fn password(form: &NasForm) -> Result<&str, CloudError> {
    match &form.secret {
        NasSecret::Password(p) => Ok(p),
        NasSecret::KeyFile(_) => Err(CloudError::Parse("a key file works only with SFTP".into())),
    }
}
