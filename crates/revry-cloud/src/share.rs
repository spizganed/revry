//! Anonymous link upload to Litterbox (temporary) or Catbox (permanent).
//! One blocking HTTPS POST with a streamed multipart body. The host
//! answers with the link as plain text.

use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, SendBody};

use crate::error::CloudError;
use crate::upload::Progress;

const MIB: u64 = 1024 * 1024;

/// How long Litterbox keeps the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expiry {
    Hour1,
    Hours12,
    Hours24,
    Hours72,
}

impl Expiry {
    pub const ALL: [Expiry; 4] = [Self::Hour1, Self::Hours12, Self::Hours24, Self::Hours72];

    /// The `time` field value of the API.
    pub fn api(self) -> &'static str {
        match self {
            Self::Hour1 => "1h",
            Self::Hours12 => "12h",
            Self::Hours24 => "24h",
            Self::Hours72 => "72h",
        }
    }

    /// The text for the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Hour1 => "1 h",
            Self::Hours12 => "12 h",
            Self::Hours24 => "24 h",
            Self::Hours72 => "72 h",
        }
    }
}

/// A link host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareHost {
    Litterbox(Expiry),
    Catbox,
}

impl ShareHost {
    pub fn name(self) -> &'static str {
        match self {
            Self::Litterbox(_) => "Litterbox",
            Self::Catbox => "Catbox",
        }
    }

    /// Biggest file the host takes, in bytes.
    pub fn limit(self) -> u64 {
        match self {
            Self::Litterbox(_) => 1024 * MIB,
            Self::Catbox => 200 * MIB,
        }
    }

    fn limit_label(self) -> &'static str {
        match self {
            Self::Litterbox(_) => "1 GB",
            Self::Catbox => "200 MB",
        }
    }

    /// Form fields before the file.
    fn fields(self) -> Vec<(&'static str, &'static str)> {
        match self {
            Self::Litterbox(t) => vec![("reqtype", "fileupload"), ("time", t.api())],
            Self::Catbox => vec![("reqtype", "fileupload")],
        }
    }

    /// Why a file of `bytes` cannot go to this host, or `None`.
    pub fn block(self, bytes: u64) -> Option<String> {
        (bytes > self.limit()).then(|| {
            format!(
                "The clip is {}. {} takes up to {}.",
                size_text(bytes),
                self.name(),
                self.limit_label()
            )
        })
    }
}

/// The two API addresses. Tests point them at a local server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareHosts {
    pub litterbox: String,
    pub catbox: String,
}

impl Default for ShareHosts {
    fn default() -> Self {
        Self {
            litterbox: "https://litterbox.catbox.moe/resources/internals/api.php".into(),
            catbox: "https://catbox.moe/user/api.php".into(),
        }
    }
}

fn size_text(bytes: u64) -> String {
    if bytes >= 1024 * MIB {
        format!("{:.1} GB", bytes as f64 / (1024 * MIB) as f64)
    } else {
        format!("{} MB", bytes.div_ceil(MIB))
    }
}

/// The multipart body around the file: bytes before it and bytes after it.
fn multipart(boundary: &str, fields: &[(&str, &str)], file_name: &str) -> (Vec<u8>, Vec<u8>) {
    let mut head = String::new();
    for (k, v) in fields {
        head.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
        ));
    }
    let safe: String = file_name
        .chars()
        .map(|c| {
            if matches!(c, '"' | '\r' | '\n' | '\\') {
                '_'
            } else {
                c
            }
        })
        .collect();
    head.push_str(&format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"fileToUpload\"; \
         filename=\"{safe}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    ));
    (
        head.into_bytes(),
        format!("\r\n--{boundary}--\r\n").into_bytes(),
    )
}

/// The link in the answer of a host. A host error is plain text too, so
/// anything that is not an `https://` link is an error.
fn parse_url(body: &str) -> Result<String, CloudError> {
    let t = body.trim();
    if t.starts_with("https://") && !t.contains(char::is_whitespace) {
        return Ok(t.to_string());
    }
    let shown: String = t.chars().take(120).collect();
    Err(CloudError::Share(format!("the host answered: {shown}")))
}

/// Counts the bytes of the file, reports them and stops on cancel.
struct Counting<'a, R> {
    inner: R,
    sent: u64,
    total: u64,
    start: std::time::Instant,
    on_progress: &'a mut dyn FnMut(Progress),
    cancel: &'a AtomicBool,
}

impl<R: Read> Read for Counting<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        let n = self.inner.read(buf)?;
        self.sent += n as u64;
        let secs = self.start.elapsed().as_secs_f64().max(0.001);
        (self.on_progress)(Progress {
            bytes: self.sent,
            total_bytes: self.total,
            speed: self.sent as f64 / secs,
            eta_secs: None,
        });
        Ok(n)
    }
}

// ring has no post-quantum key exchange, which rustls flags as deprecated.
// The classic exchange is enough for a public link host.
#[allow(deprecated)]
fn agent() -> Agent {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    let config = Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(15)))
        // The host reads the whole file before it answers.
        .timeout_recv_response(Some(Duration::from_secs(300)))
        .build();
    Agent::new_with_config(config)
}

fn boundary() -> String {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("revry-{t:x}-{:x}", std::process::id())
}

/// Upload `file` to `host` and return the public link. `on_progress` runs
/// for each chunk. When `cancel` becomes true the call ends with `Cancelled`.
pub fn share(
    hosts: &ShareHosts,
    host: ShareHost,
    file: &Path,
    on_progress: &mut dyn FnMut(Progress),
    cancel: &AtomicBool,
) -> Result<String, CloudError> {
    let f = File::open(file)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(CloudError::Share("only regular files can be shared".into()));
    }
    let bytes = meta.len();
    if let Some(why) = host.block(bytes) {
        return Err(CloudError::Share(why));
    }
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| CloudError::Parse("local file has no name".into()))?;
    let b = boundary();
    let (head, tail) = multipart(&b, &host.fields(), name);
    let total = (head.len() as u64) + bytes + (tail.len() as u64);
    let mut body = Cursor::new(head)
        .chain(Counting {
            inner: f.take(bytes),
            sent: 0,
            total: bytes,
            start: std::time::Instant::now(),
            on_progress,
            cancel,
        })
        .chain(Cursor::new(tail));
    let url = match host {
        ShareHost::Litterbox(_) => &hosts.litterbox,
        ShareHost::Catbox => &hosts.catbox,
    };
    let sent = agent()
        .post(url)
        .header("Content-Type", format!("multipart/form-data; boundary={b}"))
        .header("Content-Length", total.to_string())
        .send(SendBody::from_reader(&mut body));
    if cancel.load(Ordering::Relaxed) {
        return Err(CloudError::Cancelled);
    }
    let mut resp =
        sent.map_err(|e| CloudError::Share(format!("cannot reach {}: {e}", host.name())))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| CloudError::Share(format!("no answer from {}: {e}", host.name())))?;
    if !(200..300).contains(&status) {
        let shown: String = text.trim().chars().take(120).collect();
        return Err(CloudError::Share(format!(
            "{} refused the file (HTTP {status}): {shown}",
            host.name()
        )));
    }
    parse_url(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_has_fields_then_the_file_part() {
        let (head, tail) = multipart(
            "B",
            &ShareHost::Litterbox(Expiry::Hours24).fields(),
            "my \"clip\".mp4",
        );
        let head = String::from_utf8(head).unwrap();
        assert_eq!(
            head,
            "--B\r\nContent-Disposition: form-data; name=\"reqtype\"\r\n\r\nfileupload\r\n\
             --B\r\nContent-Disposition: form-data; name=\"time\"\r\n\r\n24h\r\n\
             --B\r\nContent-Disposition: form-data; name=\"fileToUpload\"; \
             filename=\"my _clip_.mp4\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        );
        assert_eq!(tail, b"\r\n--B--\r\n");
    }

    #[test]
    fn catbox_sends_no_time_field() {
        assert_eq!(ShareHost::Catbox.fields(), [("reqtype", "fileupload")]);
        let times: Vec<_> = Expiry::ALL.iter().map(|e| e.api()).collect();
        assert_eq!(times, ["1h", "12h", "24h", "72h"]);
    }

    #[test]
    fn limits_block_with_a_reason() {
        let lit = ShareHost::Litterbox(Expiry::Hour1);
        assert_eq!(lit.block(1024 * MIB), None);
        assert!(lit.block(1024 * MIB + 1).unwrap().contains("up to 1 GB"));
        assert_eq!(ShareHost::Catbox.block(200 * MIB), None);
        let why = ShareHost::Catbox.block(300 * MIB).unwrap();
        assert_eq!(why, "The clip is 300 MB. Catbox takes up to 200 MB.");
        assert!(
            ShareHost::Catbox
                .block(2048 * MIB)
                .unwrap()
                .contains("2.0 GB")
        );
    }

    #[test]
    fn answer_must_be_one_https_link() {
        assert_eq!(
            parse_url(" https://litter.catbox.moe/ab12.mp4\n").unwrap(),
            "https://litter.catbox.moe/ab12.mp4"
        );
        for bad in [
            "",
            "No file",
            "http://x.y/a",
            "https://a b",
            "https://a\nhttps://b",
        ] {
            assert!(matches!(parse_url(bad), Err(CloudError::Share(_))), "{bad}");
        }
    }
}
