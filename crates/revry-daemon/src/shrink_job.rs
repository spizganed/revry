//! Shrink in a child process.
//!
//! NVIDIA driver 620 has a use-after-free in libnvcuvid: freeing a young
//! NVENC session while another NVENC session is open in the same process
//! crashes. The daemon records with NVENC, so every Shrink job runs in its
//! own process: the daemon starts itself again with `--shrink-job`.
//!
//! Protocol: the parent writes one [`JobSpec`] as JSON to the child stdin.
//! The child writes one [`JobMsg`] as JSON per line to stdout. The last
//! message is `done` or `error`.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use revry_core::GpuProfile;
use revry_encode::BackendPreference;
use revry_encode::shrink::{ShrinkOptions, ShrinkTarget};
use serde::{Deserialize, Serialize};

/// The argument that starts the daemon binary as a Shrink job.
pub const JOB_ARG: &str = "--shrink-job";

/// How often the parent looks at the stop flag and the client.
const POLL: Duration = Duration::from_millis(100);
/// After SIGTERM the child gets this long to remove its temporary file.
const KILL_GRACE: Duration = Duration::from_secs(10);

/// What the child needs for one job.
#[derive(Debug, Serialize, Deserialize)]
pub struct JobSpec {
    pub input: PathBuf,
    pub output: PathBuf,
    pub target_mb: u32,
    pub profile: GpuProfile,
    pub software: bool,
}

/// One line from the child.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobMsg {
    Progress(f32),
    Done { bytes: u64, encoder: String },
    Error(String),
}

fn send(msg: &JobMsg) {
    if let Ok(line) = serde_json::to_string(msg) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

/// The child side. SIGTERM and SIGINT cancel the job, so the shrink code
/// removes its temporary file.
pub fn run_child() -> ExitCode {
    let mut text = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut text) {
        send(&JobMsg::Error(format!("job spec: {e}")));
        return ExitCode::FAILURE;
    }
    let spec: JobSpec = match serde_json::from_str(&text) {
        Ok(s) => s,
        Err(e) => {
            send(&JobMsg::Error(format!("job spec: {e}")));
            return ExitCode::FAILURE;
        }
    };
    let cancel = Arc::new(AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        if let Err(e) = signal_hook::flag::register(sig, Arc::clone(&cancel)) {
            send(&JobMsg::Error(format!("signal handler: {e}")));
            return ExitCode::FAILURE;
        }
    }
    let mut opts = ShrinkOptions::new(
        spec.profile,
        ShrinkTarget::SizeMb(f64::from(spec.target_mb)),
    );
    opts.backend = if spec.software {
        BackendPreference::Software
    } else {
        BackendPreference::Auto
    };
    let mut last = -1.0f32;
    let mut progress = |p: f32| {
        if p - last >= 0.01 || p >= 1.0 {
            last = p;
            send(&JobMsg::Progress(p));
        }
    };
    match revry_encode::shrink::shrink(&spec.input, &spec.output, &opts, &mut progress, &cancel) {
        Ok(r) => {
            send(&JobMsg::Done {
                bytes: r.output_bytes,
                encoder: r.encoder.to_string(),
            });
            ExitCode::SUCCESS
        }
        Err(e) => {
            send(&JobMsg::Error(e.to_string()));
            ExitCode::FAILURE
        }
    }
}

/// Where `revry_encode::shrink::shrink` of process `pid` writes before the
/// rename: `.<name>.<pid>.part` next to `output`.
fn part_path(output: &Path, pid: u32) -> PathBuf {
    let name = output.file_name().map_or_else(
        || "shrink".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    output.with_file_name(format!(".{name}.{pid}.part"))
}

/// The parent side. Run the job in a child process. On stop or `gone`
/// send SIGTERM; after [`KILL_GRACE`] send SIGKILL and remove the
/// temporary file of the child. Returns the output size and the encoder.
/// The caller removes the reserved output on error.
pub fn run_in_child(
    exe: &Path,
    spec: &JobSpec,
    stop: &AtomicBool,
    gone: &dyn Fn() -> bool,
) -> Result<(u64, String), String> {
    let mut cmd = Command::new(exe);
    // Keep the name of the daemon: an exe of `/proc/self/exe` gives none.
    if let Some(arg0) = std::env::args_os().next() {
        std::os::unix::process::CommandExt::arg0(&mut cmd, arg0);
    }
    let mut child = cmd
        .arg(JOB_ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
    let pid = child.id();
    let spec_json = serde_json::to_vec(spec).map_err(|e| format!("job spec: {e}"))?;
    let wrote = child
        .stdin
        .take()
        .map_or(Err(std::io::ErrorKind::BrokenPipe.into()), |mut s| {
            s.write_all(&spec_json)
        });
    if let Err(e) = wrote {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("cannot send the job: {e}"));
    }
    let stdout = child.stdout.take().ok_or("no child stdout")?;
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("revry-shrink-io".into())
        .spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(msg) = serde_json::from_str::<JobMsg>(&line) {
                    let _ = tx.send(msg);
                }
            }
        })
        .map_err(|e| format!("reader thread: {e}"))?;

    let mut result = None;
    let mut asked: Option<Instant> = None;
    let mut killed = false;
    loop {
        match rx.recv_timeout(POLL) {
            Ok(JobMsg::Progress(p)) => log::debug!("shrink: {:.0} %", p * 100.0),
            Ok(msg) => result = Some(msg),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // The child closed stdout: it ended.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        match asked {
            None => {
                if stop.load(Ordering::Relaxed) || gone() {
                    // SAFETY: plain signal to our own child.
                    unsafe { libc::kill(pid.cast_signed(), libc::SIGTERM) };
                    asked = Some(Instant::now());
                }
            }
            Some(t) if !killed && t.elapsed() > KILL_GRACE => {
                log::warn!("shrink: child {pid} ignored SIGTERM, kill");
                let _ = child.kill();
                killed = true;
            }
            Some(_) => {}
        }
    }
    let status = child.wait();
    if killed {
        let _ = std::fs::remove_file(part_path(&spec.output, pid));
    }
    match result {
        Some(JobMsg::Done { bytes, encoder }) => Ok((bytes, encoder)),
        Some(JobMsg::Error(e)) => Err(e),
        _ => Err(format!(
            "the shrink process ended without a result ({})",
            status.map_or_else(|e| e.to_string(), |s| s.to_string())
        )),
    }
}
