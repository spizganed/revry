use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use clap::Parser;
use revry_core::Config;
use revry_daemon::pipeline::SyntheticVideo;
use revry_daemon::{Daemon, Options, bind, logger, run};

#[derive(Parser)]
#[command(name = "revry-daemon", version, about = "Revry replay buffer daemon")]
struct Args {
    /// Use a synthetic test pattern, sine audio and libx264 (development)
    #[arg(long)]
    synthetic: bool,
    /// Config file (default: $XDG_CONFIG_HOME/revry/config.toml)
    #[arg(long)]
    config: Option<PathBuf>,
    /// Socket path (default: $XDG_RUNTIME_DIR/revry/daemon.sock)
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Replay length in seconds (overrides the config)
    #[arg(long)]
    buffer_seconds: Option<u32>,
    /// Do not start the tray and the hotkeys
    #[arg(long)]
    headless: bool,
    /// Run one Shrink job for the parent daemon (internal)
    #[arg(long = "shrink-job", hide = true)]
    shrink_job: bool,
    /// Play the save chime once and exit (internal; the UI cue preview)
    #[arg(long = "play-cue", hide = true)]
    play_cue: bool,
}

fn main() -> ExitCode {
    logger::init();
    set_process_name();
    let args = Args::parse();
    if args.shrink_job {
        return revry_daemon::shrink_job::run_child();
    }
    if args.play_cue {
        revry_daemon::cue::play_chime();
        return ExitCode::SUCCESS;
    }
    let config_path = args.config.unwrap_or_else(revry_core::config::config_path);
    let config = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            log::error!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let path = args.socket.unwrap_or_else(revry_core::ipc::socket_path);
    let listener = match bind(&path) {
        Ok(l) => l,
        Err(e) => {
            log::error!("cannot bind {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        if let Err(e) = signal_hook::flag::register(sig, Arc::clone(&stop)) {
            log::error!("signal handler: {e}");
            let _ = std::fs::remove_file(&path);
            return ExitCode::FAILURE;
        }
    }
    let opts = Options {
        config,
        synthetic: args.synthetic.then(SyntheticVideo::default),
        buffer_seconds: args.buffer_seconds,
        desktop: !args.headless,
        job_exe: None,
    };
    let daemon = Daemon::new(&opts, stop);
    log::info!(
        "listening on {}, clips go to {}",
        path.display(),
        daemon.save_dir().display()
    );
    run(&listener, &daemon, opts.desktop);
    let _ = std::fs::remove_file(&path);
    log::info!("stopped");
    if daemon.restart_requested() {
        // Same PID, so a service manager keeps supervising the daemon.
        // Prefer the on-disk binary so a self-update runs the new version.
        use std::os::unix::process::CommandExt;
        let mut args = std::env::args_os();
        let mut cmd = std::process::Command::new(revry_daemon::self_exe());
        if let Some(arg0) = args.next() {
            cmd.arg0(arg0);
        }
        let e = cmd.args(args).exec();
        log::error!("restart: cannot start again: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Set the process name (`comm`) to the base name of `argv[0]`. An exec of
/// `/proc/self/exe` (restart, Shrink job) names the process `exe`, which
/// `pgrep revry-daemon` and the service status do not find.
fn set_process_name() {
    let Some(arg0) = std::env::args_os().next() else {
        return;
    };
    let path = std::path::PathBuf::from(arg0);
    let Some(name) = path.file_name() else {
        return;
    };
    let Ok(name) = std::ffi::CString::new(name.as_encoded_bytes()) else {
        return;
    };
    // SAFETY: PR_SET_NAME reads a NUL-terminated string; the kernel cuts
    // it to 15 bytes.
    unsafe { libc::prctl(libc::PR_SET_NAME, name.as_ptr()) };
}
