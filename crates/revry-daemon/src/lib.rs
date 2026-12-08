//! Revry daemon: IPC server and shared state.

use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use revry_core::ipc::{self, Request, Response, StatusInfo};

/// Daemon state. Clients share it behind a `Mutex`.
#[derive(Debug, Default)]
pub struct State {
    pub paused: bool,
}

/// Bind the socket at `path`. Remove a stale socket file first.
/// Fail if a daemon answers on the path.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    ipc::prepare_socket_dir(path)?;
    if path.exists() {
        match UnixStream::connect(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("a daemon already runs on {}", path.display()),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                std::fs::remove_file(path)?;
            }
            Err(e) => return Err(e),
        }
    }
    UnixListener::bind(path)
}

/// Accept clients until `stop` is set. One thread serves each client.
pub fn serve(listener: &UnixListener, state: &Arc<Mutex<State>>, stop: &Arc<AtomicBool>) {
    if let Err(e) = listener.set_nonblocking(true) {
        eprintln!("revry-daemon: set_nonblocking: {e}");
        return;
    }
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let state = Arc::clone(state);
                let stop = Arc::clone(stop);
                std::thread::spawn(move || {
                    if let Err(e) = handle_client(stream, &state, &stop) {
                        eprintln!("revry-daemon: client error: {e}");
                    }
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => eprintln!("revry-daemon: accept: {e}"),
        }
    }
}

fn handle_client(
    mut stream: UnixStream,
    state: &Mutex<State>,
    stop: &AtomicBool,
) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    loop {
        let req: Request = match ipc::read_frame(&mut stream) {
            Ok(req) => req,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => {
                let _ = ipc::write_frame(&mut stream, &Response::Error(e.to_string()));
                return Err(e);
            }
        };
        let resp = handle_request(&req, state, stop);
        ipc::write_frame(&mut stream, &resp)?;
    }
}

/// Apply one request to the state.
pub fn handle_request(req: &Request, state: &Mutex<State>, stop: &AtomicBool) -> Response {
    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
    match req {
        Request::Clip => {
            eprintln!("revry-daemon: clip requested");
            Response::Ok
        }
        Request::Status => Response::Status(StatusInfo {
            // No capture yet.
            buffering: false,
            paused: state.paused,
            buffer_seconds: 0,
        }),
        Request::Pause => {
            state.paused = true;
            Response::Ok
        }
        Request::Resume => {
            state.paused = false;
            Response::Ok
        }
        Request::Shutdown => {
            stop.store(true, Ordering::Relaxed);
            Response::Ok
        }
    }
}
