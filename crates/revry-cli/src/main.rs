use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use clap::{Parser, Subcommand};
use revry_core::ipc::{self, Request, Response};

mod doctor;

/// The daemon reads each request at once.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Parser)]
#[command(name = "revry", version, about = "Control the Revry daemon")]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum Cmd {
    /// Save the replay buffer to a clip
    Clip,
    /// Show the daemon status
    Status,
    /// Pause the replay buffer
    Pause,
    /// Resume the replay buffer
    Resume,
    /// Shrink a clip file to a target size (the daemon runs the job)
    Shrink {
        /// The clip to shrink
        file: PathBuf,
        /// Largest output size in MB
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..))]
        target: u32,
    },
    /// Print a paste-ready system and environment report
    Doctor,
    /// Open the GUI
    Ui,
}

fn main() -> ExitCode {
    match run(Cli::parse().command.unwrap_or(Cmd::Ui)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("revry: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(cmd: Cmd) -> Result<(), String> {
    let req = match cmd {
        Cmd::Ui => return spawn_ui(),
        Cmd::Doctor => return doctor::run(),
        Cmd::Clip => Request::Clip,
        Cmd::Status => Request::Status,
        Cmd::Pause => Request::Pause,
        Cmd::Resume => Request::Resume,
        Cmd::Shrink { file, target } => Request::Shrink {
            // The daemon has its own working directory.
            input: std::path::absolute(&file).map_err(|e| format!("{}: {e}", file.display()))?,
            target_mb: target,
        },
    };
    match send(&req)? {
        Response::Ok => Ok(()),
        Response::Status(s) => {
            println!("buffering: {}", s.buffering);
            println!("paused: {}", s.paused);
            println!("halted: {}", s.halted);
            println!("buffer_seconds: {}", s.buffer_seconds);
            println!("retained_seconds: {}", s.retained_seconds);
            println!("drops: {}", s.drops);
            Ok(())
        }
        Response::Clip(path) | Response::Shrunk(path) => {
            println!("{}", path.display());
            Ok(())
        }
        Response::Error(e) => Err(format!("daemon error: {e}")),
        Response::Info(_) => Err("unexpected answer from the daemon".into()),
    }
}

fn send(req: &Request) -> Result<Response, String> {
    send_to(&ipc::socket_path(), req, ipc::reply_timeout(req))
}

/// Send `req` to the daemon on `path` and wait at most `timeout` for the
/// answer (`None`: no limit).
fn send_to(path: &Path, req: &Request, timeout: Option<Duration>) -> Result<Response, String> {
    let mut stream = UnixStream::connect(path).map_err(|e| {
        format!(
            "daemon is not running (cannot connect to {}: {e}). Start `revry-daemon`.",
            path.display()
        )
    })?;
    stream
        .set_write_timeout(Some(WRITE_TIMEOUT))
        .and_then(|()| stream.set_read_timeout(timeout))
        .map_err(|e| format!("socket: {e}"))?;
    ipc::write_frame(&mut stream, req).map_err(|e| format!("send failed: {e}"))?;
    ipc::read_frame(&mut stream).map_err(|e| match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => format!(
            "the daemon did not answer in {} s",
            timeout.unwrap_or_default().as_secs()
        ),
        _ => format!("read failed: {e}"),
    })
}

fn spawn_ui() -> Result<(), String> {
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("revry-ui")))
        .filter(|path| path.exists());
    let program = sibling.unwrap_or_else(|| "revry-ui".into());
    Command::new(&program)
        .spawn()
        .map(drop)
        .map_err(|e| format!("cannot start {}: {e}", program.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    #[test]
    fn a_daemon_that_does_not_answer_times_out() {
        let path = std::env::temp_dir().join(format!("revry-cli-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        // The daemon takes the request and never answers.
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _: Request = ipc::read_frame(&mut s).unwrap();
            std::thread::sleep(Duration::from_secs(2));
        });
        let started = Instant::now();
        let err = send_to(&path, &Request::Status, Some(Duration::from_millis(200))).unwrap_err();
        assert!(err.contains("did not answer"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn no_subcommand_defaults_to_ui() {
        let cli = Cli::try_parse_from(["revry"]).unwrap();
        assert_eq!(cli.command, None);
        assert_eq!(cli.command.unwrap_or(Cmd::Ui), Cmd::Ui);

        let doctor = Cli::try_parse_from(["revry", "doctor"]).unwrap();
        assert_eq!(doctor.command, Some(Cmd::Doctor));
    }
}
