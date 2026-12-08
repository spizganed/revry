use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Stdio;

use serde_json::Value;

use crate::error::CloudError;
use crate::rclone::Rclone;

/// One progress report of an upload.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    pub bytes: u64,
    pub total_bytes: u64,
    pub speed: f64,
    pub eta_secs: Option<u64>,
}

impl Progress {
    /// Percent done, 0 to 100.
    pub fn percent(&self) -> u8 {
        if self.total_bytes == 0 {
            return 0;
        }
        (self.bytes.saturating_mul(100) / self.total_bytes).min(100) as u8
    }
}

/// Read one line of `--use-json-log` output. Returns `None` if it is not a stats line.
pub fn parse_progress_line(line: &str) -> Option<Progress> {
    let v: Value = serde_json::from_str(line).ok()?;
    let s = v.get("stats")?;
    Some(Progress {
        bytes: s.get("bytes")?.as_u64()?,
        total_bytes: s.get("totalBytes")?.as_u64()?,
        speed: s.get("speed").and_then(Value::as_f64).unwrap_or(0.0),
        eta_secs: s.get("eta").and_then(Value::as_u64),
    })
}

fn parse_error_line(line: &str) -> Option<String> {
    let v: Value = serde_json::from_str(line).ok()?;
    if v.get("level")?.as_str()? == "error" {
        return v.get("msg")?.as_str().map(str::to_string);
    }
    None
}

impl Rclone {
    /// Upload `local_file` to `remote:folder/<file name>` with `rclone copyto`.
    /// `on_progress` runs for each stats line (about one a second).
    pub fn upload(
        &self,
        local_file: &Path,
        remote: &str,
        folder: &str,
        on_progress: &mut dyn FnMut(Progress),
    ) -> Result<(), CloudError> {
        let name = local_file
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| CloudError::Parse("local file has no name".into()))?;
        let folder = folder.trim_matches('/');
        let dest = if folder.is_empty() {
            format!("{remote}:{name}")
        } else {
            format!("{remote}:{folder}/{name}")
        };
        let mut child = self
            .command()
            .arg("copyto")
            .arg(local_file)
            .arg(&dest)
            .args(["--use-json-log", "--stats", "1s", "-v"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut last_error = None;
        if let Some(p) = child.stderr.take() {
            for line in BufReader::new(p).lines().map_while(Result::ok) {
                if let Some(pr) = parse_progress_line(&line) {
                    on_progress(pr);
                } else if let Some(e) = parse_error_line(&line) {
                    last_error = Some(e);
                }
            }
        }
        let status = child.wait()?;
        if status.success() {
            Ok(())
        } else {
            Err(CloudError::Rclone {
                code: status.code(),
                message: last_error.unwrap_or_else(|| "upload failed".into()),
            })
        }
    }
}
