//! Cloud glue for the UI: find rclone, list the remotes, connect a provider
//! and upload a clip. Every call blocks, so the views run them on the GPUI
//! background executor. The rclone work itself is in `revry-cloud`.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use revry_cloud::{
    CloudError, NasForm, NasKind, NasSecret, OAuthCredentials, OAuthProvider, Progress, Rclone,
    ShareHost, ShareHosts, remote_label,
};

/// Uploads go into this folder of the remote.
pub const UPLOAD_FOLDER: &str = "revry";
/// Limit of the NAS connection test.
pub const TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Where rclone and its config are. Tests point `bin` at the fake rclone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudPaths {
    /// `None`: find rclone in `PATH` or next to the binary.
    pub bin: Option<PathBuf>,
    /// The Revry-owned `rclone.conf`.
    pub config: PathBuf,
    /// The link hosts. Tests point them at a local server.
    pub share: ShareHosts,
}

impl CloudPaths {
    pub fn from_env() -> Self {
        Self {
            bin: None,
            config: revry_cloud::config_path(),
            share: ShareHosts::default(),
        }
    }

    pub fn rclone(&self) -> Result<Rclone, CloudError> {
        let bin = match &self.bin {
            Some(b) if !b.exists() => return Err(CloudError::RcloneNotFound),
            Some(b) => b.clone(),
            None => revry_cloud::locate_rclone()?,
        };
        Rclone::new(bin, &self.config)
    }
}

/// A connected remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub label: String,
}

/// The remotes in the Revry rclone config.
pub fn list(paths: &CloudPaths) -> Result<Vec<Remote>, CloudError> {
    let rc = paths.rclone()?;
    Ok(rc
        .list_remotes()?
        .into_iter()
        .map(|name| Remote {
            label: remote_label(&name),
            name,
        })
        .collect())
}

/// What the connect form sends.
#[derive(Clone)]
pub enum ConnectForm {
    OAuth {
        provider: OAuthProvider,
        /// Google Drive needs the user's own OAuth client.
        client_id: String,
        client_secret: String,
    },
    Nas {
        kind: NasKind,
        host: String,
        user: String,
        password: String,
        /// Private key file path for SFTP; makes `password` optional.
        key_file: String,
        path: String,
    },
}

/// Why the form cannot be sent yet, if so. Checked when the user presses
/// Connect; the view then shows the text under the form.
pub fn form_block(form: &ConnectForm) -> Option<&'static str> {
    match form {
        ConnectForm::OAuth {
            provider: OAuthProvider::Drive,
            client_id,
            client_secret,
        } if client_id.trim().is_empty() || client_secret.trim().is_empty() => Some(
            "Google Drive needs your own OAuth client ID and secret. Open Advanced to enter them.",
        ),
        ConnectForm::Nas { host, .. } if host.trim().is_empty() => {
            Some("Enter the host or the address of the server.")
        }
        ConnectForm::Nas {
            kind: NasKind::Sftp,
            password,
            key_file,
            ..
        } if password.is_empty() && key_file.trim().is_empty() => {
            Some("Enter a password or a key file.")
        }
        ConnectForm::Nas {
            kind: NasKind::S3,
            path,
            ..
        } if path.trim().is_empty() => Some("Enter the bucket name as the path."),
        _ => None,
    }
}

/// Connect a provider and return the remote name. OAuth opens the consent
/// page: `on_url` gets its address. A NAS remote is tested; a failed test
/// removes it again.
pub fn connect(
    paths: &CloudPaths,
    form: &ConnectForm,
    on_url: &mut dyn FnMut(&str),
) -> Result<String, CloudError> {
    let rc = paths.rclone()?;
    match form {
        ConnectForm::OAuth {
            provider,
            client_id,
            client_secret,
        } => {
            let filled = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
            let creds = OAuthCredentials {
                client_id: filled(client_id),
                client_secret: filled(client_secret),
            };
            rc.connect_oauth(*provider, &creds, on_url)
        }
        ConnectForm::Nas {
            kind,
            host,
            user,
            password,
            key_file,
            path,
        } => {
            let key = key_file.trim();
            let secret = if *kind == NasKind::Sftp && !key.is_empty() {
                NasSecret::KeyFile(expand_tilde(key))
            } else {
                NasSecret::Password(password.clone())
            };
            let remote = rc.add_nas(&NasForm {
                kind: *kind,
                host: host.trim().to_string(),
                user: user.trim().to_string(),
                secret,
                path: path.trim().to_string(),
            })?;
            if let Err(e) = rc.test_connection(&remote, path.trim(), TEST_TIMEOUT) {
                let _ = rc.remove_remote(&remote);
                return Err(e);
            }
            Ok(remote)
        }
    }
}

/// Expand a leading `~/` to `$HOME/`.
fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home)
            .join(rest)
            .to_string_lossy()
            .into_owned();
    }
    path.to_string()
}

/// Remove a remote.
pub fn disconnect(paths: &CloudPaths, name: &str) -> Result<(), CloudError> {
    paths.rclone()?.remove_remote(name)
}

/// Upload a clip into [`UPLOAD_FOLDER`] of `remote`.
pub fn upload(
    paths: &CloudPaths,
    clip: &Path,
    remote: &str,
    on_progress: &mut dyn FnMut(Progress),
    cancel: &AtomicBool,
) -> Result<(), CloudError> {
    paths
        .rclone()?
        .upload(clip, remote, UPLOAD_FOLDER, on_progress, cancel)
}

/// Upload a clip to a link host and return the link.
pub fn share(
    paths: &CloudPaths,
    clip: &Path,
    host: ShareHost,
    on_progress: &mut dyn FnMut(Progress),
    cancel: &AtomicBool,
) -> Result<String, CloudError> {
    revry_cloud::share(&paths.share, host, clip, on_progress, cancel)
}

/// The text for an error: what failed and what to do.
pub fn error_text(e: &CloudError) -> String {
    match e {
        CloudError::RcloneNotFound => {
            "rclone is not installed. Install the rclone package, then try again.".into()
        }
        CloudError::DriveCredentialsRequired => format!("{e}."),
        CloudError::Timeout(what) => {
            format!("No answer in time ({what}). Check the network, then try again.")
        }
        CloudError::Rclone { message, .. } => {
            format!("rclone: {message}. Check the account or the server, then try again.")
        }
        CloudError::Share(m) => {
            let m = m.trim_end_matches('.');
            format!("{m}. Check the network, then try again or pick the other host.")
        }
        CloudError::Cancelled => "Upload cancelled. Nothing was kept.".into(),
        other => format!("{other}. Try again."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    fn fake() -> (tempfile::TempDir, CloudPaths) {
        let dir = tempfile::tempdir().unwrap();
        let bin = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../revry-cloud/tests/fixtures/fake-rclone.sh");
        let paths = CloudPaths {
            bin: Some(bin),
            config: dir.path().join("revry/rclone.conf"),
            share: ShareHosts::default(),
        };
        (dir, paths)
    }

    #[test]
    fn connect_walks_the_state_machine_and_lists_the_remote() {
        let (dir, paths) = fake();
        assert_eq!(list(&paths).unwrap(), []);
        let mut urls = Vec::new();
        let form = ConnectForm::OAuth {
            provider: OAuthProvider::Dropbox,
            client_id: String::new(),
            client_secret: String::new(),
        };
        assert_eq!(form_block(&form), None);
        let remote = connect(&paths, &form, &mut |u| urls.push(u.to_string())).unwrap();
        assert_eq!(remote, "revry_dropbox");
        assert_eq!(urls.len(), 1, "the consent URL reaches the UI");
        let log = std::fs::read_to_string(dir.path().join("revry/calls.log")).unwrap();
        assert!(log.contains("config create revry_dropbox dropbox --non-interactive"));
        assert!(log.contains("--continue --state"));
        assert_eq!(
            list(&paths).unwrap(),
            [Remote {
                name: "revry_dropbox".into(),
                label: "Dropbox".into()
            }]
        );
        disconnect(&paths, "revry_dropbox").unwrap();
        assert_eq!(list(&paths).unwrap(), []);
    }

    #[test]
    fn drive_needs_credentials_before_rclone_runs() {
        let form = ConnectForm::OAuth {
            provider: OAuthProvider::Drive,
            client_id: " ".into(),
            client_secret: String::new(),
        };
        assert!(form_block(&form).is_some());
        let (_dir, paths) = fake();
        let err = connect(&paths, &form, &mut |_| {}).unwrap_err();
        assert!(matches!(err, CloudError::DriveCredentialsRequired));
        assert!(error_text(&err).contains("client ID"));
    }

    #[test]
    fn nas_test_failure_removes_the_remote() {
        let (_dir, paths) = fake();
        let form = |host: &str, path: &str| ConnectForm::Nas {
            kind: NasKind::Sftp,
            host: host.into(),
            user: "me".into(),
            password: "secret".into(),
            key_file: String::new(),
            path: path.into(),
        };
        assert!(form_block(&form("", "clips")).is_some());
        assert!(connect(&paths, &form("nas.local", "bad"), &mut |_| {}).is_err());
        assert_eq!(list(&paths).unwrap(), []);
        assert_eq!(
            connect(&paths, &form("nas.local", "clips"), &mut |_| {}).unwrap(),
            "revry_sftp"
        );
        assert_eq!(list(&paths).unwrap().len(), 1);
    }

    #[test]
    fn sftp_key_file_makes_password_optional_and_writes_key_file() {
        let (_dir, paths) = fake();
        let empty = ConnectForm::Nas {
            kind: NasKind::Sftp,
            host: "nas.local".into(),
            user: "me".into(),
            password: String::new(),
            key_file: String::new(),
            path: "clips".into(),
        };
        assert!(form_block(&empty).is_some());

        let with_key = ConnectForm::Nas {
            kind: NasKind::Sftp,
            host: "nas.local".into(),
            user: "me".into(),
            password: String::new(),
            key_file: "/home/me/.ssh/id_ed25519".into(),
            path: "clips".into(),
        };
        assert_eq!(form_block(&with_key), None);
        assert_eq!(
            connect(&paths, &with_key, &mut |_| {}).unwrap(),
            "revry_sftp"
        );
        let conf = std::fs::read_to_string(&paths.config).unwrap();
        assert!(conf.contains("key_file = /home/me/.ssh/id_ed25519"));
        assert!(!conf.contains("pass ="));
    }

    #[test]
    fn upload_reports_progress_failure_and_cancel() {
        let (dir, paths) = fake();
        let clip = dir.path().join("Revry_a.mkv");
        std::fs::write(&clip, b"x").unwrap();
        let mut seen = Vec::new();
        let never = AtomicBool::new(false);
        upload(
            &paths,
            &clip,
            "revry_dropbox",
            &mut |p| seen.push(p.percent()),
            &never,
        )
        .unwrap();
        assert_eq!(seen, [50, 100]);

        let bad = dir.path().join("fail.mkv");
        std::fs::write(&bad, b"x").unwrap();
        let err = upload(&paths, &bad, "revry_dropbox", &mut |_| {}, &never).unwrap_err();
        assert!(error_text(&err).contains("permission denied"));

        let slow = dir.path().join("slow.mkv");
        std::fs::write(&slow, b"x").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            flag.store(true, Ordering::Relaxed);
        });
        let err = upload(&paths, &slow, "revry_dropbox", &mut |_| {}, &cancel).unwrap_err();
        t.join().unwrap();
        assert!(matches!(err, CloudError::Cancelled));
    }

    #[test]
    fn missing_rclone_says_what_to_do() {
        assert!(error_text(&CloudError::RcloneNotFound).contains("Install"));
    }
}
