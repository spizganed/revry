//! Clip editor export: trim and per-track audio gain in one pass.
//!
//! Video and unchanged audio tracks are stream copies. A muted track is
//! left out. A track with another gain goes through the decoder, a gain
//! stage and the Opus encoder. The packet selection is the one of `remux`
//! (`mux::Selector`), so a result without gain edits matches `remux` with
//! `range_ns` and `drop_streams`.

use std::fmt;
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use ff::format::Sample;
use ff::format::sample::Type as SampleType;
use ff::software::resampling;
use ff::{ChannelLayout, Rational, Rescale, codec, decoder, format, frame, media};
use ffmpeg_next as ff;

use crate::audio::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, AudioEncoder, DEFAULT_AUDIO_BITRATE};
use crate::frame::{EncodedPacket, TIME_BASE_DEN};
use crate::mux::{
    Container, DtsFill, Pick, Selector, add_copy_stream, copied_metadata, open_output, to_ns,
    write_remuxed,
};
use crate::{EncodeError, init};

/// Lowest bitrate of a re-encoded track in bit/s.
const MIN_BITRATE: u32 = 64_000;
/// Highest bitrate of a re-encoded track in bit/s.
const MAX_BITRATE: u32 = 256_000;

/// What happens to one audio stream of the input.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackEdit {
    /// Index of the audio stream in the input.
    pub stream: usize,
    /// 0.0 drops the stream, 1.0 copies it unchanged, other values
    /// re-encode it with that linear gain.
    pub gain: f32,
}

/// What `export` changes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExportOptions {
    /// Keep [in, out) in ns, same meaning as `RemuxOptions::range_ns`
    /// (the start snaps back to the video keyframe at or before `in`).
    /// `None` keeps the whole file.
    pub range_ns: Option<(i64, i64)>,
    /// Audio streams not listed are copied unchanged.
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

/// Write `output` from `input`: stream copy for video and for audio with
/// gain 1.0, drop gain 0.0, and re-encode other gains to Opus.
///
/// The Opus bitrate is the measured bitrate of the source track, kept in
/// 64..=256 kbit/s, else `DEFAULT_AUDIO_BITRATE`. The track keeps its title
/// and language. Samples clamp to [-1, 1].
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
    let part = part_path(output);
    // A stale file of an old crash is not ours to keep.
    let _ = std::fs::remove_file(&part);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .map_err(|e| ExportError::io(format!("create {}", part.display()), e))?;

    let result = run(
        input,
        &part,
        Container::from_path(output),
        opts,
        progress,
        cancel,
    )
    .and_then(|()| {
        // Another process can make `output` after the first check.
        if output.exists() {
            return Err(ExportError::io(
                output.display().to_string(),
                io::ErrorKind::AlreadyExists.into(),
            ));
        }
        std::fs::rename(&part, output)
            .map_err(|e| ExportError::io(format!("rename to {}", output.display()), e))
    });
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

/// `.<name>.part` next to `output`.
fn part_path(output: &Path) -> PathBuf {
    let name = output
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "export".into());
    output.with_file_name(format!(".{name}.part"))
}

/// What happens to one input stream.
enum Lane {
    Drop,
    Copy,
    Reenc(Box<Reenc>),
}

/// The output file with the state of each stream.
struct Job {
    octx: format::context::Output,
    lanes: Vec<Lane>,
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
            Lane::Reenc(r) => r.send(&pkt, start_ns, &mut self.octx, &self.out_tb)?,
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

/// The measured bitrate of an input audio stream in bit/s, if known.
fn source_bitrate(ist: &format::stream::Stream<'_>) -> Option<u32> {
    // SAFETY: `codecpar` is valid while the input context exists.
    let par = unsafe { (*ist.parameters().as_ptr()).bit_rate };
    let from_tag = || {
        // Matroska writes the measured rate as the `BPS` tag.
        ist.metadata()
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("BPS"))
            .and_then(|(_, v)| v.trim().parse::<i64>().ok())
    };
    let bps = Some(par).filter(|b| *b > 0).or_else(from_tag)?;
    u32::try_from(bps).ok()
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
            Some(g) if g != 1.0 => {
                let out_index = octx.nb_streams() as usize;
                let kbps = source_bitrate(&ist)
                    .map_or(DEFAULT_AUDIO_BITRATE, |b| b.clamp(MIN_BITRATE, MAX_BITRATE));
                let r = Reenc::open(&ist, g, kbps, out_index)?;
                add_copy_stream(
                    &mut octx,
                    r.enc.stream_params().parameters.clone(),
                    copied_metadata(&ist),
                )?;
                lanes.push(Lane::Reenc(Box::new(r)));
                map.push(Some(out_index));
            }
            _ => {
                map.push(Some(octx.nb_streams() as usize));
                add_copy_stream(&mut octx, ist.parameters(), copied_metadata(&ist))?;
                lanes.push(Lane::Copy);
            }
        }
    }
    let reference = ictx
        .streams()
        .best(media::Type::Video)
        .map(|s| s.index())
        .filter(|i| map[*i].is_some())
        .or_else(|| map.iter().position(Option::is_some))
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
    let kept: Vec<bool> = map.iter().map(Option::is_some).collect();
    let mut select = Selector::new(opts.range_ns, reference, &kept);
    let mut job = Job {
        octx,
        lanes,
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
    for lane in &mut job.lanes {
        if let Lane::Reenc(r) = lane {
            r.finish(start, &mut job.octx, &job.out_tb)?;
        }
    }
    job.octx.write_trailer()?;
    Ok(())
}

/// An audio track that goes through gain and the Opus encoder.
struct Reenc {
    dec: decoder::Audio,
    rs: Option<resampling::Context>,
    enc: AudioEncoder,
    gain: f32,
    /// Interleaved stereo samples that wait for a full block.
    pending: Vec<f32>,
    /// Time of the first pending sample in ns, from the output start.
    next_ns: Option<i64>,
    in_tb: Rational,
    out_index: usize,
}

impl Reenc {
    fn open(
        ist: &format::stream::Stream<'_>,
        gain: f32,
        bitrate: u32,
        out_index: usize,
    ) -> Result<Self, ExportError> {
        let dec = codec::context::Context::from_parameters(ist.parameters())?
            .decoder()
            .audio()?;
        let enc = AudioEncoder::open(bitrate, out_index, "")?;
        Ok(Self {
            dec,
            rs: None,
            enc,
            gain,
            pending: Vec::new(),
            next_ns: None,
            in_tb: ist.time_base(),
            out_index,
        })
    }

    fn send(
        &mut self,
        pkt: &ff::Packet,
        start_ns: i64,
        octx: &mut format::context::Output,
        out_tb: &[Rational],
    ) -> Result<(), ExportError> {
        self.dec.send_packet(pkt)?;
        self.drain_dec(start_ns, octx, out_tb)
    }

    fn drain_dec(
        &mut self,
        start_ns: i64,
        octx: &mut format::context::Output,
        out_tb: &[Rational],
    ) -> Result<(), ExportError> {
        let mut f = frame::Audio::empty();
        loop {
            match self.dec.receive_frame(&mut f) {
                Ok(()) => self.push(&mut f, start_ns, octx, out_tb)?,
                Err(e) if again(&e) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn push(
        &mut self,
        f: &mut frame::Audio,
        start_ns: i64,
        octx: &mut format::context::Output,
        out_tb: &[Rational],
    ) -> Result<(), ExportError> {
        if self.next_ns.is_none() {
            let ts = f
                .timestamp()
                .or(f.pts())
                .unwrap_or(0)
                .rescale(self.in_tb, Rational(1, 1_000_000_000));
            // The track starts at the output start, like the video.
            self.next_ns = Some((ts - start_ns).max(0));
        }
        if f.channel_layout().bits() == 0 {
            f.set_channel_layout(ChannelLayout::default(i32::from(f.channels())));
        }
        if self.rs.is_none() {
            self.rs = Some(resampling::Context::get(
                f.format(),
                f.channel_layout(),
                f.rate(),
                Sample::F32(SampleType::Packed),
                ChannelLayout::STEREO,
                AUDIO_RATE as u32,
            )?);
        }
        let mut conv = out_frame(f.samples() * 2 + 1024);
        if let Some(rs) = self.rs.as_mut() {
            rs.run(f, &mut conv)?;
        }
        self.take(&conv);
        self.encode_blocks(false, octx, out_tb)
    }

    /// Apply the gain and queue the samples.
    fn take(&mut self, conv: &frame::Audio) {
        if conv.samples() > 0 {
            let s = conv.plane::<f32>(0);
            let g = self.gain;
            self.pending.extend(
                s[..conv.samples() * AUDIO_CHANNELS]
                    .iter()
                    .map(|v| (v * g).clamp(-1.0, 1.0)),
            );
        }
    }

    fn encode_blocks(
        &mut self,
        pad: bool,
        octx: &mut format::context::Output,
        out_tb: &[Rational],
    ) -> Result<(), ExportError> {
        let block = AUDIO_FRAME * AUDIO_CHANNELS;
        if pad && !self.pending.is_empty() && !self.pending.len().is_multiple_of(block) {
            let n = block - self.pending.len() % block;
            self.pending.extend(std::iter::repeat_n(0.0, n));
        }
        let mut done = 0;
        while self.pending.len() - done >= block {
            let ns = self.next_ns.unwrap_or(0);
            for p in self.enc.encode(ns, &self.pending[done..done + block])? {
                write_encoded(octx, self.out_index, out_tb[self.out_index], &p)?;
            }
            self.next_ns = Some(ns + 1_000_000_000 * AUDIO_FRAME as i64 / i64::from(AUDIO_RATE));
            done += block;
        }
        self.pending.drain(..done);
        Ok(())
    }

    fn finish(
        &mut self,
        start_ns: i64,
        octx: &mut format::context::Output,
        out_tb: &[Rational],
    ) -> Result<(), ExportError> {
        self.dec.send_eof()?;
        self.drain_dec(start_ns, octx, out_tb)?;
        while let Some(rs) = self.rs.as_mut() {
            let mut conv = out_frame(4096);
            rs.flush(&mut conv)?;
            if conv.samples() == 0 {
                break;
            }
            self.take(&conv);
        }
        self.encode_blocks(true, octx, out_tb)?;
        for p in self.enc.finish()? {
            write_encoded(octx, self.out_index, out_tb[self.out_index], &p)?;
        }
        Ok(())
    }
}

/// An output frame for the resampler, with room for `samples` frames.
/// The resampler never allocates by itself.
fn out_frame(samples: usize) -> frame::Audio {
    let mut f = frame::Audio::new(
        Sample::F32(SampleType::Packed),
        samples,
        ChannelLayout::STEREO,
    );
    f.set_rate(AUDIO_RATE as u32);
    f
}

fn again(e: &ff::Error) -> bool {
    matches!(e, ff::Error::Other { errno } if *errno == ff::util::error::EAGAIN)
        || matches!(e, ff::Error::Eof)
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
