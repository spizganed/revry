//! Clip editor export: trim and per-track audio gain in one pass.
//!
//! Video and other non-audio tracks are stream copies. The audio tracks
//! that are not muted go through the decoder, their gain and `Mixer` into
//! one Opus track titled "Mix". The packet selection is the one of `remux`
//! (`mux::Selector`).

use std::fmt;
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ff::{Rational, Rescale, format, media};
use ffmpeg_next as ff;

use crate::audio::DEFAULT_AUDIO_BITRATE;
use crate::frame::{EncodedPacket, TIME_BASE_DEN};
use crate::mix::Mixer;
use crate::mux::{
    Container, DtsFill, Pick, Selector, add_copy_stream, copied_metadata, open_output,
    stream_metadata, to_ns, write_remuxed,
};
use crate::{EncodeError, init};

/// Title of the mixed audio track.
const MIX_TITLE: &str = "Mix";

/// What happens to one audio stream of the input.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackEdit {
    /// Index of the audio stream in the input.
    pub stream: usize,
    /// Linear gain in the mix. 0.0 leaves the stream out.
    pub gain: f32,
}

/// What `export` changes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExportOptions {
    /// Keep [in, out) in ns, same meaning as `RemuxOptions::range_ns`
    /// (the start snaps back to the video keyframe at or before `in`).
    /// `None` keeps the whole file.
    pub range_ns: Option<(i64, i64)>,
    /// Audio streams not listed enter the mix at gain 1.0.
    pub audio: Vec<TrackEdit>,
}

/// Export error.
#[derive(Debug)]
pub enum ExportError {
    Cancelled,
    /// A file system step failed. `what` names the step and the path.
    Io {
        what: String,
        err: io::Error,
    },
    Encode(EncodeError),
}

impl ExportError {
    /// The OS errno if the cause is a file system error (`ENOSPC`,
    /// `EROFS`, `EACCES`, `ENOENT` ...). It comes from an `io::Error` or
    /// from an FFmpeg `Error::Other`.
    pub fn errno(&self) -> Option<i32> {
        match self {
            Self::Io { err, .. } => err.raw_os_error(),
            Self::Encode(EncodeError::Ffmpeg(ff::Error::Other { errno })) => Some(*errno),
            _ => None,
        }
    }

    fn io(what: impl Into<String>, err: io::Error) -> Self {
        Self::Io {
            what: what.into(),
            err,
        }
    }
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "export cancelled"),
            Self::Io { what, err } => write!(f, "{what}: {err}"),
            Self::Encode(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ExportError {}

impl From<EncodeError> for ExportError {
    fn from(e: EncodeError) -> Self {
        Self::Encode(e)
    }
}

impl From<ff::Error> for ExportError {
    fn from(e: ff::Error) -> Self {
        Self::Encode(e.into())
    }
}

/// Write `output` from `input`: stream copy for the video, and one Opus
/// track "Mix" of all audio tracks at their gains. Gain 0.0 leaves a track
/// out. With no audio left, the output has no audio track.
///
/// The Opus bitrate is `DEFAULT_AUDIO_BITRATE`. The mix adds the tracks and
/// limits the peaks (see `mix.rs`).
///
/// The output goes to a temporary file `.<name>.part` in the output folder.
/// It becomes `output` on success. On an error or a cancel the function
/// removes it. It never changes `input`. It fails with an `Io` error if
/// `output` exists (no overwrite) or is the same file as `input`.
///
/// `progress(f)` gets 0.0..=1.0 (output time over the output length of the
/// reference video stream), at most about 100 times, and 1.0 at the end.
/// `cancel` is read for each packet. When set, the result is `Cancelled`.
pub fn export(
    input: &Path,
    output: &Path,
    opts: &ExportOptions,
    progress: &mut dyn FnMut(f64),
    cancel: &AtomicBool,
) -> Result<(), ExportError> {
    init()?;
    if cancel.load(Ordering::Relaxed) {
        return Err(ExportError::Cancelled);
    }
    if let Some((a, b)) = opts.range_ns
        && (a < 0 || b <= a)
    {
        return Err(EncodeError::BadRange(a, b).into());
    }
    check_paths(input, output)?;
    let part = create_part_file(output)?;

    let result = run(
        input,
        &part,
        Container::from_path(output),
        opts,
        progress,
        cancel,
    )
    .and_then(|()| publish_no_overwrite(&part, output));
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    } else {
        progress(1.0);
    }
    result
}

/// Fail if `output` exists or is `input`.
fn check_paths(input: &Path, output: &Path) -> Result<(), ExportError> {
    let dir = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let same = match (
        std::fs::canonicalize(input),
        std::fs::canonicalize(dir),
        output.file_name(),
    ) {
        (Ok(i), Ok(d), Some(n)) => i == d.join(n),
        _ => false,
    };
    if same {
        return Err(ExportError::io(
            format!("output is the input: {}", output.display()),
            io::ErrorKind::InvalidInput.into(),
        ));
    }
    // `symlink_metadata` also sees a dangling link.
    if output.symlink_metadata().is_ok() {
        return Err(ExportError::io(
            format!("output exists: {}", output.display()),
            io::ErrorKind::AlreadyExists.into(),
        ));
    }
    Ok(())
}

static PART_SEQ: AtomicU64 = AtomicU64::new(0);

/// Create a unique `.<name>.<pid>.<seq>.part` file next to `output`.
fn create_part_file(output: &Path) -> Result<PathBuf, ExportError> {
    let name = output
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "export".into());
    let pid = std::process::id();
    for _ in 0..1024 {
        let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
        let part = output.with_file_name(format!(".{name}.{pid}.{seq}.part"));
        match OpenOptions::new().write(true).create_new(true).open(&part) {
            Ok(_) => return Ok(part),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(ExportError::io(format!("create {}", part.display()), e)),
        }
    }
    Err(ExportError::io(
        format!("create temp file for {}", output.display()),
        io::ErrorKind::AlreadyExists.into(),
    ))
}

/// Publish `part` to `output` without overwriting an existing file or symlink.
fn publish_no_overwrite(part: &Path, output: &Path) -> Result<(), ExportError> {
    match std::fs::hard_link(part, output) {
        Ok(()) => {
            let _ = std::fs::remove_file(part);
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            Err(ExportError::io(output.display().to_string(), e))
        }
        Err(e) if e.kind() == io::ErrorKind::Unsupported => {
            if output.symlink_metadata().is_ok() {
                return Err(ExportError::io(
                    output.display().to_string(),
                    io::ErrorKind::AlreadyExists.into(),
                ));
            }
            std::fs::rename(part, output)
                .map_err(|e| ExportError::io(format!("rename to {}", output.display()), e))
        }
        Err(e) => Err(ExportError::io(
            format!("publish to {}", output.display()),
            e,
        )),
    }
}

/// What happens to one input stream.
enum Lane {
    Drop,
    Copy,
    /// An audio stream in the mix.
    Mix,
}

/// The output file with the state of each stream.
struct Job {
    octx: format::context::Output,
    lanes: Vec<Lane>,
    /// The mixed audio and its output stream index.
    mixer: Option<(Mixer, usize)>,
    dts_fill: Vec<DtsFill>,
    /// Input index to output index.
    map: Vec<Option<usize>>,
    in_tb: Vec<Rational>,
    out_tb: Vec<Rational>,
}

impl Job {
    /// Write one selected packet of input stream `i`.
    fn emit(&mut self, i: usize, pkt: ff::Packet, start_ns: i64) -> Result<(), ExportError> {
        match &mut self.lanes[i] {
            Lane::Drop => {}
            Lane::Copy => write_remuxed(
                &mut self.octx,
                pkt,
                &mut self.dts_fill[i],
                start_ns,
                self.in_tb[i],
                self.map[i],
                &self.out_tb,
            )?,
            Lane::Mix => {
                if let Some((m, oi)) = &mut self.mixer {
                    for p in m.send(i, &pkt, start_ns)? {
                        write_encoded(&mut self.octx, *oi, self.out_tb[*oi], &p)?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Reports 0..1 in whole percent steps, and never goes back.
struct Progress<'a> {
    cb: &'a mut dyn FnMut(f64),
    last: i64,
    /// Output length in ns, from the first reference packet.
    end_ns: Option<i64>,
}

impl Progress<'_> {
    fn at(&mut self, start_ns: i64, pts_ns: i64) {
        let Some(end) = self.end_ns.filter(|e| *e > start_ns) else {
            return;
        };
        let frac = (pts_ns - start_ns) as f64 / (end - start_ns) as f64;
        // 1.0 is for the end of the export.
        let pct = ((frac * 100.0) as i64).clamp(0, 99);
        if pct > self.last {
            self.last = pct;
            (self.cb)(pct as f64 / 100.0);
        }
    }
}

fn run(
    input: &Path,
    part: &Path,
    container: Container,
    opts: &ExportOptions,
    progress: &mut dyn FnMut(f64),
    cancel: &AtomicBool,
) -> Result<(), ExportError> {
    let mut ictx = format::input(input)?;
    let mut octx = open_output(part, container)?;

    for e in &opts.audio {
        match ictx.stream(e.stream) {
            Some(s) if s.parameters().medium() == media::Type::Audio => {}
            _ => return Err(EncodeError::UnknownStream(e.stream).into()),
        }
        if e.gain.is_nan() || e.gain.is_infinite() || e.gain < 0.0 {
            return Err(EncodeError::Profile(format!("bad gain {}", e.gain)).into());
        }
    }
    // The last edit of a stream wins.
    let gain_of = |i: usize| opts.audio.iter().rfind(|e| e.stream == i).map(|e| e.gain);

    let mut mixer = Mixer::open(DEFAULT_AUDIO_BITRATE, MIX_TITLE)?;
    let mut lanes = Vec::new();
    let mut map: Vec<Option<usize>> = Vec::new();
    let mut in_tb = Vec::new();
    let mut dts_fill = Vec::new();
    for ist in ictx.streams() {
        in_tb.push(ist.time_base());
        dts_fill.push(DtsFill::new(&ist));
        let is_audio = ist.parameters().medium() == media::Type::Audio;
        let gain = if is_audio { gain_of(ist.index()) } else { None };
        match gain {
            Some(0.0) => {
                lanes.push(Lane::Drop);
                map.push(None);
            }
            _ if is_audio => {
                mixer.add(
                    ist.index(),
                    ist.parameters(),
                    ist.time_base(),
                    gain.unwrap_or(1.0),
                )?;
                lanes.push(Lane::Mix);
                map.push(None);
            }
            _ => {
                map.push(Some(octx.nb_streams() as usize));
                add_copy_stream(&mut octx, ist.parameters(), copied_metadata(&ist))?;
                lanes.push(Lane::Copy);
            }
        }
    }
    // The mix stream comes after the copied streams.
    let mixer = if mixer.is_empty() {
        None
    } else {
        let index = octx.nb_streams() as usize;
        add_copy_stream(
            &mut octx,
            mixer.stream_params().parameters.clone(),
            stream_metadata(mixer.stream_params()),
        )?;
        Some((mixer, index))
    };
    // The video sets the start of a range. Without video, the first kept
    // stream does. An input with audio only has the mix as its reference.
    let is_kept = |i: usize| !matches!(lanes[i], Lane::Drop);
    let reference = ictx
        .streams()
        .best(media::Type::Video)
        .map(|s| s.index())
        .filter(|i| is_kept(*i))
        .or_else(|| (0..lanes.len()).find(|i| is_kept(*i)))
        .ok_or(EncodeError::Empty)?;

    octx.write_header_with(container.header_options())?;
    let out_tb: Vec<Rational> = octx.streams().map(|s| s.time_base()).collect();

    // End of the output on the input clock, for the progress.
    let duration_ns = Some(ictx.duration())
        .filter(|d| *d > 0)
        .map(|d| d.rescale(Rational(1, 1_000_000), Rational(1, 1_000_000_000)));
    let end_ns = match (opts.range_ns, duration_ns) {
        (Some((_, b)), Some(d)) => Some(b.min(d)),
        (Some((_, b)), None) => Some(b),
        (None, d) => d,
    };
    let mut prog = Progress {
        cb: progress,
        last: -1,
        end_ns,
    };

    if let Some((a, _)) = opts.range_ns {
        // Same seek as `remux`: the demuxer picks the keyframe at or
        // before the in point.
        let ts = a / 1000;
        ictx.seek(ts, ..ts)?;
    }
    let kept: Vec<bool> = lanes.iter().map(|l| !matches!(l, Lane::Drop)).collect();
    let mut select = Selector::new(opts.range_ns, reference, &kept);
    let mut job = Job {
        octx,
        lanes,
        mixer,
        dts_fill,
        map,
        in_tb,
        out_tb,
    };
    // Packets read before the start is known, with their input index.
    let mut held: Vec<(usize, ff::Packet)> = Vec::new();

    for (ist, pkt) in ictx.packets() {
        if cancel.load(Ordering::Relaxed) {
            return Err(ExportError::Cancelled);
        }
        let i = ist.index();
        let tb = job.in_tb[i];
        let pts_ns = pkt.pts().map(|t| to_ns(t, tb));
        let dts_ns = pkt.dts().map(|t| to_ns(t, tb));
        match select.pick(i, pkt.is_key(), pts_ns, dts_ns) {
            Pick::Skip => continue,
            Pick::Stop => break,
            Pick::Hold => {
                held.push((i, pkt));
                continue;
            }
            Pick::Write => {}
        }
        let start = select.start_ns().unwrap_or(0);
        for (hi, hpkt) in std::mem::take(&mut held) {
            let htb = job.in_tb[hi];
            let hpts = hpkt.pts().map(|t| to_ns(t, htb));
            let hdts = hpkt.dts().map(|t| to_ns(t, htb));
            if select.pick(hi, hpkt.is_key(), hpts, hdts) == Pick::Write {
                job.emit(hi, hpkt, start)?;
            }
        }
        job.emit(i, pkt, start)?;
        if i == reference
            && let Some(t) = pts_ns.or(dts_ns)
        {
            prog.at(start, t);
        }
    }
    let start = select.start_ns().unwrap_or(0);
    if let Some((m, oi)) = &mut job.mixer {
        for p in m.finish(start)? {
            write_encoded(&mut job.octx, *oi, job.out_tb[*oi], &p)?;
        }
    }
    job.octx.write_trailer()?;
    Ok(())
}

/// Write an Opus packet (times in microseconds) to output stream `index`.
fn write_encoded(
    octx: &mut format::context::Output,
    index: usize,
    tb: Rational,
    p: &EncodedPacket,
) -> Result<(), ExportError> {
    let mut pkt = ff::Packet::copy(&p.data);
    pkt.set_pts(Some(p.pts));
    pkt.set_dts(Some(p.dts));
    pkt.set_duration(p.duration);
    pkt.set_flags(ff::packet::Flags::KEY);
    pkt.rescale_ts(Rational(1, TIME_BASE_DEN), tb);
    pkt.set_stream(index);
    pkt.set_position(-1);
    pkt.write_interleaved(octx)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_part_file_is_unique_and_preserves_existing_part() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("clip.mkv");
        let existing = dir.path().join(".clip.mkv.part");
        std::fs::write(&existing, b"keep").unwrap();

        let p1 = create_part_file(&output).unwrap();
        let p2 = create_part_file(&output).unwrap();
        assert_ne!(p1, p2);
        assert_ne!(p1, existing);
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep");
    }

    #[test]
    fn publish_no_overwrite_rejects_existing_and_dangling_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join(".out.part");
        std::fs::write(&part, b"new").unwrap();

        let existing = dir.path().join("existing.mkv");
        std::fs::write(&existing, b"old").unwrap();
        assert!(publish_no_overwrite(&part, &existing).is_err());
        assert_eq!(std::fs::read(&existing).unwrap(), b"old");

        let dangling = dir.path().join("dangling.mkv");
        std::os::unix::fs::symlink(dir.path().join("missing"), &dangling).unwrap();
        assert!(publish_no_overwrite(&part, &dangling).is_err());
        assert!(dangling.symlink_metadata().is_ok());

        let fresh = dir.path().join("fresh.mkv");
        publish_no_overwrite(&part, &fresh).unwrap();
        assert_eq!(std::fs::read(&fresh).unwrap(), b"new");
        assert!(!part.exists());
    }
}
