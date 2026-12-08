use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use revry_daemon::{State, bind, serve};

fn main() -> ExitCode {
    let path = revry_core::ipc::socket_path();
    let listener = match bind(&path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("revry-daemon: cannot bind {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        if let Err(e) = signal_hook::flag::register(sig, Arc::clone(&stop)) {
            eprintln!("revry-daemon: signal handler: {e}");
            let _ = std::fs::remove_file(&path);
            return ExitCode::FAILURE;
        }
    }
    eprintln!("revry-daemon: listening on {}", path.display());
    serve(&listener, &Arc::new(Mutex::new(State::default())), &stop);
    let _ = std::fs::remove_file(&path);
    eprintln!("revry-daemon: stopped");
    ExitCode::SUCCESS
}
