use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use serde::Deserialize;

use crate::error::CloudError;
use crate::rclone::{
    Rclone, TempConfig, rclone_error, read_ini_section, read_lossy_lines, restrict_config,
    upsert_ini_section, validate_ini_value, wait_deadline,
};

/// Cloud providers that use a browser OAuth consent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthProvider {
    Drive,
    Dropbox,
    OneDrive,
}

impl OAuthProvider {
    pub const ALL: [Self; 3] = [Self::Drive, Self::Dropbox, Self::OneDrive];

    /// The name to show in the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Drive => "Google Drive",
            Self::Dropbox => "Dropbox",
            Self::OneDrive => "OneDrive",
        }
    }

    /// The rclone backend type.
    pub fn rclone_type(self) -> &'static str {
        match self {
            Self::Drive => "drive",
            Self::Dropbox => "dropbox",
            Self::OneDrive => "onedrive",
        }
    }

    /// The remote name in the Revry config: `revry_<provider>`.
    pub fn remote_name(self) -> String {
        format!("revry_{}", self.rclone_type())
    }
}

/// Optional OAuth client credentials. Google Drive needs them.
#[derive(Clone, Default)]
pub struct OAuthCredentials {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
}

impl std::fmt::Debug for OAuthCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthCredentials")
            .field("client_id", &self.client_id.is_some())
            .field("client_secret", &"<hidden>")
            .finish()
    }
}

impl OAuthCredentials {
    fn present(&self) -> bool {
        let ok = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
        ok(&self.client_id) && ok(&self.client_secret)
    }
}

/// One turn of the rclone config state machine (the JSON rclone prints).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Question {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub option: Option<QuestionOption>,
    #[serde(default)]
    pub error: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct QuestionOption {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub default_str: String,
    #[serde(default)]
    pub examples: Vec<QuestionExample>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct QuestionExample {
    #[serde(default)]
    pub value: String,
}

impl Question {
    /// Parse the JSON that `config create` or `config update` prints.
    pub fn parse(stdout: &str) -> Result<Self, CloudError> {
        serde_json::from_str(stdout.trim()).map_err(|e| CloudError::Parse(e.to_string()))
    }

    /// True when the state machine has no more questions.
    pub fn is_done(&self) -> bool {
        self.state.is_empty()
    }

    /// The answer Revry gives: local browser, else the default, else the first example.
    pub fn answer(&self) -> Result<String, CloudError> {
        let Some(opt) = &self.option else {
            return Ok(String::new());
        };
        match opt.name.as_str() {
            "config_is_local" => Ok("true".into()),
            // rclone asks for a pasted token only when no local browser exists.
            "config_token" => Err(CloudError::OAuth(
                "rclone asked for a pasted token; a local browser is required".into(),
            )),
            _ if !opt.default_str.is_empty() => Ok(opt.default_str.clone()),
            _ => Ok(opt
                .examples
                .first()
                .map(|e| e.value.clone())
                .unwrap_or_default()),
        }
    }
}

/// The auth URL is in an rclone NOTICE line.
pub(crate) fn parse_auth_url(line: &str) -> Option<String> {
    if !line.contains("go to the following link") {
        return None;
    }
    let start = line.find("http")?;
    Some(line[start..].trim().to_string())
}

const MAX_TURNS: usize = 16;

impl Rclone {
    /// Connect an OAuth provider. Blocks until the user finishes the browser step.
    ///
    /// `on_url` runs when rclone prints the consent URL. The UI opens it.
    /// Returns the remote name (`revry_<provider>`).
    pub fn connect_oauth(
        &self,
        provider: OAuthProvider,
        creds: &OAuthCredentials,
        on_url: &mut dyn FnMut(&str),
    ) -> Result<String, CloudError> {
        if provider == OAuthProvider::Drive && !creds.present() {
            return Err(CloudError::DriveCredentialsRequired);
        }
        let remote = provider.remote_name();
        let mut envs: Vec<(String, String)> = Vec::new();
        if creds.present() {
            let id = creds.client_id.as_deref().unwrap();
            let secret = creds.client_secret.as_deref().unwrap();
            validate_ini_value(id, "client_id")?;
            validate_ini_value(secret, "client_secret")?;
            let upper = remote.to_ascii_uppercase();
            envs.push((format!("RCLONE_CONFIG_{upper}_CLIENT_ID"), id.to_string()));
            envs.push((
                format!("RCLONE_CONFIG_{upper}_CLIENT_SECRET"),
                secret.to_string(),
            ));
        }
        let staging = TempConfig::new_next_to(&self.config)?;

        let args: Vec<String> = vec![
            "config".into(),
            "create".into(),
            remote.clone(),
            provider.rclone_type().into(),
            "--non-interactive".into(),
        ];
        let mut q = self.turn(&staging.path, &args, &envs, on_url)?;

        for _ in 0..MAX_TURNS {
            if !q.error.is_empty() {
                return Err(CloudError::OAuth(q.error));
            }
            if q.is_done() {
                let mut pairs = read_ini_section(&staging.path, &remote)?;
                if creds.present() {
                    let id = creds.client_id.as_deref().unwrap();
                    let secret = creds.client_secret.as_deref().unwrap();
                    set_kv(&mut pairs, "client_id", id);
                    set_kv(&mut pairs, "client_secret", secret);
                }
                let refs: Vec<(&str, &str)> = pairs
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                upsert_ini_section(&self.config, &remote, &refs)?;
                return Ok(remote);
            }
            let result = q.answer()?;
            let args: Vec<String> = [
                "config",
                "update",
                &remote,
                "--continue",
                "--state",
                &q.state,
                "--result",
                &result,
                "--non-interactive",
            ]
            .map(String::from)
            .to_vec();
            q = self.turn(&staging.path, &args, &envs, on_url)?;
        }
        Err(CloudError::OAuth("too many config turns".into()))
    }

    /// Run one state machine turn and stream the auth URL to `on_url`.
    fn turn(
        &self,
        config: &Path,
        args: &[String],
        envs: &[(String, String)],
        on_url: &mut dyn FnMut(&str),
    ) -> Result<Question, CloudError> {
        let mut cmd = Self::command_with_config(&self.bin, config);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut out_pipe = child.stdout.take();
        let out = thread::spawn(move || {
            let mut s = String::new();
            if let Some(p) = out_pipe.as_mut() {
                let _ = std::io::Read::read_to_string(p, &mut s);
            }
            s
        });
        let err_pipe = child.stderr.take();
        let (tx, rx) = mpsc::channel::<String>();
        let err = thread::spawn(move || {
            let mut all = String::new();
            if let Some(p) = err_pipe {
                read_lossy_lines(p, |line| {
                    if let Some(url) = parse_auth_url(line) {
                        let _ = tx.send(url);
                    }
                    all.push_str(line);
                    all.push('\n');
                });
            }
            all
        });

        let start = Instant::now();
        loop {
            let left = self.oauth_timeout.saturating_sub(start.elapsed());
            match rx.recv_timeout(left) {
                Ok(url) => on_url(&url),
                // The sender is gone: rclone closed stderr, so it exits.
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CloudError::Timeout("oauth browser step"));
                }
            }
        }
        let left = self.oauth_timeout.saturating_sub(start.elapsed());
        let code = wait_deadline(&mut child, left, "oauth browser step")?;
        let stdout = out.join().unwrap_or_default();
        let stderr = err.join().unwrap_or_default();
        restrict_config(config);
        if code != Some(0) || stdout.trim().is_empty() {
            return Err(rclone_error(&crate::rclone::Output {
                stdout,
                stderr,
                code,
            }));
        }
        Question::parse(&stdout)
    }
}

fn set_kv(pairs: &mut Vec<(String, String)>, key: &str, val: &str) {
    if let Some((_, existing)) = pairs.iter_mut().find(|(k, _)| k == key) {
        *existing = val.to_string();
    } else {
        pairs.push((key.to_string(), val.to_string()));
    }
}
