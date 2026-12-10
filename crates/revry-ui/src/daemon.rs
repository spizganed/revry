//! Daemon link: `Status` polling over IPC, Resume, Shrink jobs, and
//! starting `revry-daemon` when it does not run.

use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use revry_core::ipc::{self, Request, Response, StatusInfo};

/// IPC read and write timeout. The daemon answers `Status` at once.
const IPC_TIMEOUT: Duration = Duration::from_secs(2);

/// What the UI knows about the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonState {
    /// No answer yet (first poll).
    Unknown,
    /// The socket does not answer.
    NotRunning,
    /// The UI started the daemon and waits for its socket.
    Starting,
    Running(StatusInfo),
    /// The daemon answered with an error, or the start failed.
    Failed(String),
}

/// The status footer content, from the state. Pure, so tests cover it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FooterView {
    pub tone: Tone,
    /// Short status text.
    pub text: String,
    /// A second line with the reason or the next step.
    pub hint: Option<String>,
    pub action: Option<FooterAction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Live recording: vermilion.
    Live,
    Quiet,
    Error,
    /// A wait with a spinner.
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FooterAction {
    StartDaemon,
    Resume,
}

impl FooterAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::StartDaemon => "Start",
            Self::Resume => "Resume",
        }
    }
}

impl DaemonState {
    pub fn footer(&self) -> FooterView {
        let view = |tone, text: &str, hint: Option<&str>, action| FooterView {
            tone,
            text: text.to_string(),
            hint: hint.map(str::to_string),
            action,
        };
        let mut footer = match self {
            Self::Unknown => view(Tone::Busy, "Connecting to the daemon", None, None),
            Self::NotRunning => view(
                Tone::Error,
                "Daemon not running",
                Some("No replay buffer. Start it to record."),
                Some(FooterAction::StartDaemon),
            ),
            Self::Starting => view(Tone::Busy, "Starting the daemon", None, None),
            Self::Failed(msg) => FooterView {
                tone: Tone::Error,
                text: "Daemon error".into(),
                hint: Some(msg.clone()),
                action: Some(FooterAction::StartDaemon),
            },
            Self::Running(s) if s.halted => view(
                Tone::Quiet,
                "Capture stopped",
                Some("The screen share was cancelled. Resume to pick a screen."),
                Some(FooterAction::Resume),
            ),
            Self::Running(s) if s.paused => view(
                Tone::Quiet,
                "Paused",
                Some("The replay buffer is off."),
                Some(FooterAction::Resume),
            ),
            Self::Running(s) if s.buffering => FooterView {
                tone: Tone::Live,
                text: format!("REC {}s", s.buffer_seconds),
                hint: None,
                action: None,
            },
            Self::Running(_) => view(
                Tone::Quiet,
                "Waiting for capture",
                Some("The buffer starts when capture starts."),
                None,
            ),
        };
        if let Self::Running(s) = self
            && let Some(key_hint) = &s.hotkey_hint
        {
            let key = format!("Save key not bound. {key_hint}");
            footer.hint = Some(match footer.hint.take() {
                Some(own) => format!("{own} {key}"),
                None => key,
            });
        }
        footer
    }
}

/// Send one request and read the answer.
pub fn request(socket: &Path, req: &Request) -> io::Result<Response> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(IPC_TIMEOUT))?;
    stream.set_write_timeout(Some(IPC_TIMEOUT))?;
    ipc::write_frame(&mut stream, req)?;
    ipc::read_frame(&mut stream)
}

/// Cancels a running `shrink` call. The daemon stops the job when the
/// client closes the socket.
#[derive(Debug, Clone, Default)]
pub struct ShrinkCancel {
    cancelled: Arc<AtomicBool>,
    stream: Arc<Mutex<Option<UnixStream>>>,
}

impl ShrinkCancel {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(stream) = self.stream.lock().ok().and_then(|mut s| s.take()) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

/// Send a Shrink job and wait for its end. It blocks for the whole job, so
/// there is no read timeout. `cancel` closes the socket.
pub fn shrink(
    socket: &Path,
    input: &Path,
    target_mb: u32,
    cancel: &ShrinkCancel,
) -> io::Result<Response> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(IPC_TIMEOUT))?;
    if let Ok(mut slot) = cancel.stream.lock() {
        *slot = Some(stream.try_clone()?);
    }
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let req = Request::Shrink {
        input: input.to_path_buf(),
        target_mb,
    };
    ipc::write_frame(&mut stream, &req)?;
    ipc::read_frame(&mut stream)
}

/// Poll once. A missing socket or a refused connection means not running.
pub fn poll(socket: &Path) -> DaemonState {
    match request(socket, &Request::Status) {
        Ok(Response::Status(s)) => DaemonState::Running(s),
        Ok(Response::Error(e)) => DaemonState::Failed(e),
        Ok(other) => DaemonState::Failed(format!("unexpected answer: {other:?}")),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            DaemonState::NotRunning
        }
        Err(e) => DaemonState::Failed(format!("cannot read the daemon status: {e}")),
    }
}

/// The daemon binary: next to this binary if it is there, else from `PATH`.
pub fn daemon_program() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("revry-daemon")))
        .filter(|path| path.exists())
        .unwrap_or_else(|| "revry-daemon".into())
}

/// Start the daemon in its own process group, so it stays when the UI
/// closes. Its output goes to the journal of the session (inherited
/// stderr is closed on purpose: the UI has no terminal).
pub fn start(program: &Path) -> io::Result<()> {
    let mut child = Command::new(program)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| {
            io::Error::new(e.kind(), format!("cannot start {}: {e}", program.display()))
        })?;
    let _ = std::thread::Builder::new()
        .name("revry-ui-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(buffering: bool, paused: bool, halted: bool) -> DaemonState {
        status_with(buffering, paused, halted, None)
    }

    fn status_with(
        buffering: bool,
        paused: bool,
        halted: bool,
        hotkey_hint: Option<&str>,
    ) -> DaemonState {
        DaemonState::Running(StatusInfo {
            buffering,
            paused,
            halted,
            buffer_seconds: 60,
            retained_seconds: 0,
            drops: 0,
            hotkey_hint: hotkey_hint.map(str::to_string),
        })
    }

    #[test]
    fn footer_states() {
        let rec = status(true, false, false).footer();
        assert_eq!((rec.tone, rec.text.as_str()), (Tone::Live, "REC 60s"));
        assert_eq!(rec.action, None);
        let paused = status(false, true, false).footer();
        assert_eq!(paused.action, Some(FooterAction::Resume));
        let halted = status(false, false, true).footer();
        assert_eq!(halted.text, "Capture stopped");
        assert_eq!(halted.action, Some(FooterAction::Resume));
        let down = DaemonState::NotRunning.footer();
        assert_eq!(down.text, "Daemon not running");
        assert_eq!(down.action, Some(FooterAction::StartDaemon));
        assert_eq!(status(false, false, false).footer().tone, Tone::Quiet);
    }

    #[test]
    fn footer_shows_the_unbound_save_key() {
        let hint = Some("Bind revry clip in your desktop's shortcut settings");
        let rec = status_with(true, false, false, hint).footer();
        assert_eq!(rec.text, "REC 60s");
        assert_eq!(
            rec.hint.as_deref(),
            Some("Save key not bound. Bind revry clip in your desktop's shortcut settings")
        );
        let paused = status_with(false, true, false, hint).footer();
        assert!(
            paused
                .hint
                .unwrap()
                .starts_with("The replay buffer is off. Save key not bound.")
        );
        assert_eq!(status(true, false, false).footer().hint, None);
    }

    #[test]
    fn missing_socket_is_not_running() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(poll(&dir.path().join("none.sock")), DaemonState::NotRunning);
    }

    #[test]
    fn shrink_sends_the_job_and_cancel_closes_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let req: Request = ipc::read_frame(&mut s).unwrap();
            assert_eq!(
                req,
                Request::Shrink {
                    input: "/c/a.mkv".into(),
                    target_mb: 25
                }
            );
            ipc::write_frame(&mut s, &Response::Shrunk("/c/a_25mb.mp4".into())).unwrap();
            // The second client waits; its cancel ends the read.
            // The cancel can come before or after the request.
            let (mut s, _) = listener.accept().unwrap();
            let mut rest = Vec::new();
            let _ = std::io::Read::read_to_end(&mut s, &mut rest);
        });
        let cancel = ShrinkCancel::default();
        let res = shrink(&sock, Path::new("/c/a.mkv"), 25, &cancel).unwrap();
        assert_eq!(res, Response::Shrunk("/c/a_25mb.mp4".into()));
        let cancel = ShrinkCancel::default();
        let c2 = cancel.clone();
        let sock2 = sock.clone();
        let client = std::thread::spawn(move || shrink(&sock2, Path::new("/c/a.mkv"), 10, &c2));
        // Cancel only after the client holds the socket.
        while cancel.stream.lock().unwrap().is_none() {
            std::thread::yield_now();
        }
        cancel.cancel();
        assert!(client.join().unwrap().is_err());
        server.join().unwrap();
    }

    #[test]
    fn poll_reads_a_status() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let req: Request = ipc::read_frame(&mut s).unwrap();
            assert_eq!(req, Request::Status);
            let info = StatusInfo {
                buffering: true,
                paused: false,
                halted: false,
                buffer_seconds: 42,
                retained_seconds: 0,
                drops: 0,
                hotkey_hint: None,
            };
            ipc::write_frame(&mut s, &Response::Status(info)).unwrap();
        });
        let state = poll(&sock);
        server.join().unwrap();
        assert_eq!(state.footer().text, "REC 42s");
    }

    #[test]
    fn start_succeeds_for_short_lived_process() {
        start(Path::new("true")).unwrap();
    }
}
