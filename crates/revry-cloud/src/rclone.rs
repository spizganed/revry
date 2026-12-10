use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::CloudError;
use crate::nas::NasKind;
use crate::oauth::OAuthProvider;

/// Path of the Revry-owned rclone config: `$XDG_CONFIG_HOME/revry/rclone.conf`.
pub fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("revry").join("rclone.conf")
}

/// Find `rclone`: first in `PATH`, then next to the running binary.
pub fn locate_rclone() -> Result<PathBuf, CloudError> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    locate_in(std::env::var_os("PATH"), exe_dir.as_deref()).ok_or(CloudError::RcloneNotFound)
}

pub(crate) fn locate_in(path_var: Option<OsString>, exe_dir: Option<&Path>) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = path_var
        .map(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("rclone"))
                .collect()
        })
        .unwrap_or_default();
    if let Some(dir) = exe_dir {
        candidates.push(dir.join("rclone"));
        candidates.push(dir.join("../libexec/revry/rclone"));
    }
    candidates.into_iter().find(|c| is_executable(c))
}

fn is_executable(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Captured result of one rclone call.
pub(crate) struct Output {
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
}

/// Handle to an rclone binary and the Revry config file.
#[derive(Debug, Clone)]
pub struct Rclone {
    pub(crate) bin: PathBuf,
    pub(crate) config: PathBuf,
    pub(crate) oauth_timeout: Duration,
    pub(crate) command_timeout: Duration,
}

impl Rclone {
    /// Use `bin` with the config file at `config`. Creates the file with mode 0600 if absent.
    pub fn new(bin: impl Into<PathBuf>, config: impl Into<PathBuf>) -> Result<Self, CloudError> {
        let config = config.into();
        ensure_config(&config)?;
        Ok(Self {
            bin: bin.into(),
            config,
            oauth_timeout: Duration::from_secs(300),
            command_timeout: Duration::from_secs(30),
        })
    }

    /// Locate rclone and use the default Revry config path.
    pub fn locate() -> Result<Self, CloudError> {
        Self::new(locate_rclone()?, config_path())
    }

    /// Limit for the browser step of an OAuth flow. Default 300 s.
    pub fn with_oauth_timeout(mut self, d: Duration) -> Self {
        self.oauth_timeout = d;
        self
    }

    /// Limit for short calls (config, obscure, connection test). Default 30 s.
    pub fn with_command_timeout(mut self, d: Duration) -> Self {
        self.command_timeout = d;
        self
    }

    pub fn config_file(&self) -> &Path {
        &self.config
    }

    /// Build a command with `--config` first and stdin set to null.
    pub(crate) fn command(&self) -> Command {
        Self::command_with_config(&self.bin, &self.config)
    }

    /// Build a command for a specific config file with `--config` first and stdin set to null.
    pub(crate) fn command_with_config(bin: &Path, config: &Path) -> Command {
        let mut c = Command::new(bin);
        c.arg("--config").arg(config);
        c.stdin(Stdio::null());
        c
    }

    /// Run rclone with `args`, optionally feeding `stdin_data`, and wait at most `timeout`.
    pub(crate) fn run(
        &self,
        args: &[&str],
        stdin_data: Option<&[u8]>,
        timeout: Duration,
        what: &'static str,
    ) -> Result<Output, CloudError> {
        let mut cmd = self.command();
        cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        if stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd.spawn()?;
        if let (Some(data), Some(mut si)) = (stdin_data, child.stdin.take()) {
            // The data is small. A broken pipe means rclone already exited.
            let _ = si.write_all(data);
        }
        let out = drain(child.stdout.take());
        let err = drain(child.stderr.take());
        let code = wait_deadline(&mut child, timeout, what)?;
        let stdout = out.join().unwrap_or_default();
        let stderr = err.join().unwrap_or_default();
        restrict_config(&self.config);
        Ok(Output {
            stdout,
            stderr,
            code,
        })
    }

    /// `rclone obscure -`: the plain text goes through stdin, never through arguments.
    pub(crate) fn obscure(&self, plain: &str) -> Result<String, CloudError> {
        let o = self.run(
            &["obscure", "-"],
            Some(plain.as_bytes()),
            self.command_timeout,
            "rclone obscure",
        )?;
        if o.code != Some(0) {
            return Err(rclone_error(&o));
        }
        let s = o.stdout.trim();
        if s.is_empty() {
            return Err(CloudError::Parse("empty obscure output".into()));
        }
        Ok(s.to_string())
    }

    /// Names of the remotes in the Revry config, sorted, without the trailing `:`.
    pub fn list_remotes(&self) -> Result<Vec<String>, CloudError> {
        let o = self.run(
            &["listremotes"],
            None,
            self.command_timeout,
            "rclone listremotes",
        )?;
        if o.code != Some(0) {
            return Err(rclone_error(&o));
        }
        let mut names: Vec<String> = o
            .stdout
            .lines()
            .map(|l| l.trim().trim_end_matches(':'))
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        names.sort();
        Ok(names)
    }

    /// Remove a remote from the Revry config. A missing remote is not an error.
    pub fn remove_remote(&self, name: &str) -> Result<(), CloudError> {
        self.delete_remote(name)
    }

    /// Delete a remote. A missing remote is not an error.
    pub(crate) fn delete_remote(&self, name: &str) -> Result<(), CloudError> {
        validate_remote_name(name)?;
        let o = self.run(
            &["config", "delete", "--", name],
            None,
            self.command_timeout,
            "rclone config delete",
        )?;
        if o.code == Some(0) {
            Ok(())
        } else {
            Err(rclone_error(&o))
        }
    }
}

/// The name to show for a Revry remote, such as "Google Drive" for `revry_drive`.
/// Any other name stays as it is.
pub fn remote_label(name: &str) -> String {
    let oauth = OAuthProvider::ALL
        .iter()
        .find(|p| p.remote_name() == name)
        .map(|p| p.label());
    let nas = NasKind::ALL
        .iter()
        .find(|k| k.remote_name() == name)
        .map(|k| k.label());
    oauth.or(nas).unwrap_or(name).to_string()
}

pub(crate) fn rclone_error(o: &Output) -> CloudError {
    let message = o
        .stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no message")
        .trim()
        .to_string();
    CloudError::Rclone {
        code: o.code,
        message,
    }
}

fn drain<R: Read + Send + 'static>(r: Option<R>) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut r) = r {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            s = String::from_utf8_lossy(&buf).into_owned();
        }
        s
    })
}

pub(crate) fn wait_deadline(
    child: &mut Child,
    timeout: Duration,
    what: &'static str,
) -> Result<Option<i32>, CloudError> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code());
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CloudError::Timeout(what));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn ensure_config(path: &Path) -> Result<(), CloudError> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    restrict_config(path);
    Ok(())
}

/// Keep the config file private: it holds tokens.
pub(crate) fn restrict_config(path: &Path) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

/// Reject remote names that rclone could parse as flags or connection strings.
pub(crate) fn validate_remote_name(name: &str) -> Result<(), CloudError> {
    if name.is_empty()
        || name.starts_with('-')
        || name
            .chars()
            .any(|c| matches!(c, ':' | ',' | '/' | '\\') || c.is_whitespace() || c.is_control())
    {
        return Err(CloudError::Parse(format!("invalid remote name: {name:?}")));
    }
    Ok(())
}

/// Reject control characters that would break INI section formatting.
pub(crate) fn validate_ini_value(val: &str, field: &str) -> Result<(), CloudError> {
    if val.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        return Err(CloudError::Parse(format!(
            "{field} contains invalid control characters"
        )));
    }
    Ok(())
}

/// Read lines from `r` without aborting on non-UTF-8 bytes.
pub(crate) fn read_lossy_lines<R: Read>(r: R, mut on_line: impl FnMut(&str)) {
    let mut reader = BufReader::new(r);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                let line = String::from_utf8_lossy(&buf);
                on_line(&line);
            }
        }
    }
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Create a unique `0600` file in `dir` without following symlinks or overwriting.
fn create_unique_private(dir: &Path, prefix: &str) -> Result<(PathBuf, fs::File), CloudError> {
    let pid = std::process::id();
    loop {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".{prefix}.{pid}.{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(f) => return Ok((path, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(CloudError::Io(e)),
        }
    }
}

/// Write `contents` to `path` atomically with `0600` permissions.
fn write_private_atomic(path: &Path, contents: &str) -> Result<(), CloudError> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    let (tmp_path, mut f) = create_unique_private(dir, "rclone.conf")?;
    if let Err(e) = f.write_all(contents.as_bytes()).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp_path);
        return Err(CloudError::Io(e));
    }
    drop(f);
    restrict_config(&tmp_path);
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CloudError::Io(e));
    }
    restrict_config(path);
    Ok(())
}

/// Remove `[section]` from INI text, returning the remaining lines.
fn strip_ini_section(ini: &str, section: &str) -> String {
    let header = format!("[{section}]");
    let mut out = String::new();
    let mut skip = false;
    for line in ini.lines() {
        let trimmed = line.trim();
        if trimmed == header {
            skip = true;
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            skip = false;
        }
        if !skip {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Insert or replace `[section]` in `config_path` atomically with `0600` mode.
pub(crate) fn upsert_ini_section(
    config_path: &Path,
    section: &str,
    entries: &[(&str, &str)],
) -> Result<(), CloudError> {
    validate_remote_name(section)?;
    for (k, v) in entries {
        validate_ini_value(k, "config key")?;
        validate_ini_value(v, k)?;
    }
    let existing = match fs::read_to_string(config_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(CloudError::Io(e)),
    };
    let mut body = strip_ini_section(&existing, section);
    if !body.is_empty() && !body.ends_with("\n\n") {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push('\n');
    }
    body.push_str(&format!("[{section}]\n"));
    for (k, v) in entries {
        body.push_str(&format!("{k} = {v}\n"));
    }
    write_private_atomic(config_path, &body)
}

/// Read all `key = value` pairs from `[section]` in `config_path`.
pub(crate) fn read_ini_section(
    config_path: &Path,
    section: &str,
) -> Result<Vec<(String, String)>, CloudError> {
    let text = fs::read_to_string(config_path)?;
    let header = format!("[{section}]");
    let mut in_section = false;
    let mut pairs = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == header {
            in_section = true;
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_section {
                break;
            }
            continue;
        }
        if in_section && let Some((k, v)) = trimmed.split_once('=') {
            pairs.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok(pairs)
}

/// Temporary `0600` config file for staging OAuth setup, removed on drop.
pub(crate) struct TempConfig {
    pub(crate) path: PathBuf,
}

impl TempConfig {
    pub(crate) fn new_next_to(config_path: &Path) -> Result<Self, CloudError> {
        let dir = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(dir)?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        let (path, f) = create_unique_private(dir, "rclone.staging")?;
        drop(f);
        Ok(Self { path })
    }
}

impl Drop for TempConfig {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locate_prefers_path_then_bundled() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let mk = |d: &Path| {
            let p = d.join("rclone");
            fs::write(&p, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let pa = mk(a.path());
        let pb = mk(b.path());
        let path = std::env::join_paths([a.path()]).unwrap();
        assert_eq!(locate_in(Some(path), Some(b.path())), Some(pa));
        assert_eq!(locate_in(None, Some(b.path())), Some(pb));
        assert_eq!(locate_in(None, None), None);
    }
}
