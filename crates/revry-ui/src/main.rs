use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use revry_ui::AppOptions;

const USAGE: &str = "usage: revry-ui [--open <clip>] [--bench <seconds>]

  --open <clip>      open a clip at start
  --bench <seconds>  play the opened clip, print player numbers, then quit";

fn main() -> ExitCode {
    let mut opts = AppOptions::from_config();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--open" => match args.next() {
                Some(path) => opts.open = Some(PathBuf::from(path)),
                None => return usage(),
            },
            "--bench" => match args.next().and_then(|s| s.parse::<u64>().ok()) {
                Some(secs) => opts.bench = Some(Duration::from_secs(secs)),
                None => return usage(),
            },
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            _ => return usage(),
        }
    }
    if opts.bench.is_some() && opts.open.is_none() {
        eprintln!("revry-ui: --bench needs --open <clip>");
        return ExitCode::FAILURE;
    }
    revry_ui::run(opts);
    ExitCode::SUCCESS
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::FAILURE
}
