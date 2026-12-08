//! Smoke test: encode 10 s of synthetic 720p30 with libx264 into a 5 s
//! replay buffer, then save it.
//!
//! Usage: `cargo run -p revry-encode --example smoke -- <out.mkv|out.mp4>`

#[path = "../tests/common/mod.rs"]
mod common;

use std::path::PathBuf;

use revry_encode::{Container, save};

fn main() {
    let Some(path) = std::env::args_os().nth(1).map(PathBuf::from) else {
        eprintln!("usage: smoke <out.mkv|out.mp4>");
        std::process::exit(2);
    };
    let (buf, params) = common::record(10, 5);
    let snap = buf.snapshot();
    println!(
        "buffer: {} packets, {} bytes, {:.2} s",
        snap.packets.len(),
        buf.bytes(),
        snap.duration() as f64 / 1e6
    );
    if let Err(e) = save(&snap, &[params], &path, Container::from_path(&path)) {
        eprintln!("save failed: {e}");
        std::process::exit(1);
    }
    let (dur, codecs) = common::probe(&path);
    println!("{}: {dur:.2} s, codecs {codecs:?}", path.display());
}
