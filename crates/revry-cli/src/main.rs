use std::os::unix::net::UnixStream;
use std::process::{Command, ExitCode};

use clap::{Parser, Subcommand};
use revry_core::ipc::{self, Request, Response};

#[derive(Parser)]
#[command(name = "revry", version, about = "Control the Revry daemon")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Save the replay buffer to a clip
    Clip,
    /// Show the daemon status
    Status,
    /// Pause the replay buffer
    Pause,
    /// Resume the replay buffer
    Resume,
    /// Open the GUI
    Ui,
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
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
        Cmd::Clip => Request::Clip,
        Cmd::Status => Request::Status,
        Cmd::Pause => Request::Pause,
        Cmd::Resume => Request::Resume,
    };
    match send(&req)? {
        Response::Ok => Ok(()),
        Response::Status(s) => {
            println!("buffering: {}", s.buffering);
            println!("paused: {}", s.paused);
            println!("buffer_seconds: {}", s.buffer_seconds);
            println!("drops: {}", s.drops);
            Ok(())
        }
        Response::Clip(path) => {
            println!("{}", path.display());
            Ok(())
        }
        Response::Error(e) => Err(format!("daemon error: {e}")),
    }
}

fn send(req: &Request) -> Result<Response, String> {
    let path = ipc::socket_path();
    let mut stream = UnixStream::connect(&path).map_err(|e| {
        format!(
            "daemon is not running (cannot connect to {}: {e}). Start `revry-daemon`.",
            path.display()
        )
    })?;
    ipc::write_frame(&mut stream, req).map_err(|e| format!("send failed: {e}"))?;
    ipc::read_frame(&mut stream).map_err(|e| format!("read failed: {e}"))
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
