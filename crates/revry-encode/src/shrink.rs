//! Shrink / Compress: re-encode a clip to a target size or a CRF.
//!
//! The target is a size in MB (1 MB = 1 000 000 bytes) or a CRF. The size
//! mode turns the target into a video bitrate with `plan_bitrate`, then
//! encodes with the backend of the GPU profile:
//!
//! - NVENC: one pass with `rc=vbr`. `multipass=qres` is the fast pass.
//!   `multipass=fullres` and preset p7 are the slower high-efficiency pass.
//! - VA-API: `rc_mode=VBR`, one pass. VA-API has no 2-pass mode.
//! - Software (tests only): libx264 or libx265 with real 2-pass and a
//!   stats file in a temporary directory.
//!
//! The encoder candidates come from `candidates`. Each option set of a
//! candidate gets the job rate control on top (`with_rate`). `Auto` has no
//! software candidate: the spec allows software only on user request.
//!
//! VA-API needs a hardware frames context (see `encoder.rs`). Until that
//! exists, Shrink skips VA-API candidates. With no other candidate,
//! `shrink` fails with `NoEncoder` before it makes a file. `has_encoder`
//! tells this up front.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ff::format::Pixel;
use ff::format::Sample;
use ff::format::sample::Type as SampleType;
use ff::software::{resampling, scaling};
use ff::{
    ChannelLayout, Dictionary, Rational, Rescale, codec, decoder, encoder, format, frame, media,
};
use ffmpeg_next as ff;
use revry_core::GpuProfile;

use crate::audio::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, AudioEncoder};
use crate::backend::{Backend, BackendPreference, Candidate, Codec, EncoderOptions, candidates};
use crate::frame::{EncodedPacket, TIME_BASE_DEN};
use crate::mux::Container;
use crate::{EncodeError, init};

/// Share of the target size the streams may use. The rest is for the
/// container (index, headers) and for rate control error.
const SIZE_MARGIN: f64 = 0.97;
/// A retry aims at this share of the target size. Smaller than
/// `SIZE_MARGIN`, because the first try already missed.
const RETRY_MARGIN: f64 = 0.95;
/// Most extra video encodes after a size target is missed.
const MAX_RETRIES: usize = 2;
/// Share of the progress range for each try (first try, then each retry).
const TRY_SPANS: [(f32, f32); MAX_RETRIES + 1] = [(0.0, 0.7), (0.7, 0.15), (0.85, 0.15)];
/// Lowest video bitrate in kbit/s. A lower target is an error.
pub const MIN_VIDEO_KBPS: u32 = 150;
/// Opus bitrate of one track when the audio does not fit as a copy.
pub const FALLBACK_AUDIO_KBPS: u32 = 48;
/// A stream copy is kept only when the audio uses at most this share of the
/// stream budget (or when each track is already at the fallback bitrate).
const MAX_COPY_SHARE: f64 = 0.25;
/// Bytes in one MB of the target.
const MB: f64 = 1_000_000.0;
/// Time base of the video encoder.
const ENC_TB: Rational = Rational(1, 90_000);

/// What the user wants.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ShrinkTarget {
    /// Output at most this many MB.
    SizeMb(f64),
    /// Constant quality. 0 is best, 51 is worst.
    Crf(u8),
}

/// Presets of the Shrink popover.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ShrinkPreset {
    Discord10Mb,
    Mb25,
    Mb50,
    CustomMb(f64),
    CustomCrf(u8),
}

impl ShrinkPreset {
    pub fn target(self) -> ShrinkTarget {
        match self {
            Self::Discord10Mb => ShrinkTarget::SizeMb(10.0),
            Self::Mb25 => ShrinkTarget::SizeMb(25.0),
            Self::Mb50 => ShrinkTarget::SizeMb(50.0),
            Self::CustomMb(mb) => ShrinkTarget::SizeMb(mb),
            Self::CustomCrf(c) => ShrinkTarget::Crf(c),
        }
    }
}

/// What the audio tracks do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPlan {
    /// Stream copy of every track.
    Copy,
    /// Opus re-encode of every track.
    Opus { kbps_per_track: u32 },
}

/// Bitrates for a size target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitratePlan {
    pub video_kbps: u32,
    pub audio: AudioPlan,
}

/// Shrink error.
#[derive(Debug)]
pub enum ShrinkError {
    Encode(EncodeError),
    /// The target is below the smallest possible output.
    TargetTooSmall {
        target_bytes: u64,
        min_bytes: u64,
    },
    BadTarget(String),
    /// The output is still over the target after the retries.
    TargetMissed {
        bytes: u64,
        target_bytes: u64,
    },
    /// The input has no video stream, or no duration.
    BadInput(String),
    Cancelled,
}

impl std::fmt::Display for ShrinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Encode(e) => write!(f, "{e}"),
            Self::TargetTooSmall {
                target_bytes,
                min_bytes,
            } => write!(
                f,
                "target {target_bytes} bytes is too small, the minimum is {min_bytes} bytes"
            ),
            Self::TargetMissed {
                bytes,
                target_bytes,
            } => write!(
                f,
                "output is {bytes} bytes, over the target of {target_bytes} bytes"
            ),
            Self::BadTarget(m) => write!(f, "bad target: {m}"),
            Self::BadInput(m) => write!(f, "bad input: {m}"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for ShrinkError {}

impl From<EncodeError> for ShrinkError {
    fn from(e: EncodeError) -> Self {
        Self::Encode(e)
    }
}

impl From<ff::Error> for ShrinkError {
    fn from(e: ff::Error) -> Self {
        Self::Encode(e.into())
    }
}

/// Video and audio bitrates for a size target. Pure.
///
/// The streams may use 97 % of `target_bytes`. `audio_copy_kbps` is the
/// measured total bitrate of the input audio tracks, `tracks` their count.
///
/// Audio choice: all tracks stay. The tracks are stream-copied when they
/// use at most a quarter of the budget (or each track is already at 48 kbit/s
/// or less) and the video keeps at least `MIN_VIDEO_KBPS`. Otherwise every
/// track is re-encoded as Opus at 48 kbit/s. The plan never drops a track.
/// When the video still falls below `MIN_VIDEO_KBPS`, the target is
/// impossible and the result is `TargetTooSmall`.
pub fn plan_bitrate(
    target_bytes: u64,
    duration_s: f64,
    audio_copy_kbps: f64,
    tracks: usize,
) -> Result<BitratePlan, ShrinkError> {
    if !duration_s.is_finite() || duration_s <= 0.0 {
        return Err(ShrinkError::BadInput("duration is not positive".into()));
    }
    let budget = target_bytes as f64 * 8.0 * SIZE_MARGIN / duration_s / 1000.0;
    let floor = f64::from(MIN_VIDEO_KBPS);
    let fallback = f64::from(FALLBACK_AUDIO_KBPS) * tracks as f64;
    let per_track = if tracks > 0 {
        audio_copy_kbps / tracks as f64
    } else {
        0.0
    };
    let prefer_copy = tracks == 0
        || audio_copy_kbps <= budget * MAX_COPY_SHARE
        || per_track <= f64::from(FALLBACK_AUDIO_KBPS);
    if prefer_copy && budget - audio_copy_kbps >= floor {
        return Ok(BitratePlan {
            video_kbps: (budget - audio_copy_kbps) as u32,
            audio: AudioPlan::Copy,
        });
    }
    if tracks > 0 && budget - fallback >= floor {
        return Ok(BitratePlan {
            video_kbps: (budget - fallback) as u32,
            audio: AudioPlan::Opus {
                kbps_per_track: FALLBACK_AUDIO_KBPS,
            },
        });
    }
    let min_audio = audio_copy_kbps.min(fallback);
    let min_bytes = ((floor + min_audio) * 1000.0 * duration_s / 8.0 / SIZE_MARGIN).ceil() as u64;
    Err(ShrinkError::TargetTooSmall {
        target_bytes,
        min_bytes,
    })
}

/// Video bitrate in kbit/s for a retry after an output of `actual_bytes`
/// missed `target_bytes`. Pure.
///
/// The audio and the container use `audio_kbps` of the bytes and stay the
/// same. The video part scales so that the whole file lands on
/// `RETRY_MARGIN` of the target. `None` when the result is below
/// `MIN_VIDEO_KBPS`.
fn retry_video_kbps(
    prev_kbps: u32,
    target_bytes: u64,
    actual_bytes: u64,
    audio_kbps: f64,
    duration_s: f64,
) -> Option<u32> {
    let other = audio_kbps * 1000.0 * duration_s / 8.0;
    let video = (actual_bytes as f64 - other).max(1.0);
    let room = target_bytes as f64 * RETRY_MARGIN - other;
    let kbps = f64::from(prev_kbps) * room / video;
    (kbps >= f64::from(MIN_VIDEO_KBPS)).then_some(kbps as u32)
}

/// Video bitrate in kbit/s when the audio uses `audio_kbps`. Pure.
///
/// `plan_bitrate` guesses the Opus size from the nominal bitrate. Opus runs
/// in VBR mode, so the real size differs. `shrink` measures the real size
/// with an audio-only pass and calls this function with it.
pub fn video_kbps_after_audio(
    target_bytes: u64,
    duration_s: f64,
    audio_kbps: f64,
) -> Result<u32, ShrinkError> {
    let budget = target_bytes as f64 * 8.0 * SIZE_MARGIN / duration_s / 1000.0;
    let floor = f64::from(MIN_VIDEO_KBPS);
    if budget - audio_kbps >= floor {
        return Ok((budget - audio_kbps) as u32);
    }
    let min_bytes = ((floor + audio_kbps) * 1000.0 * duration_s / 8.0 / SIZE_MARGIN).ceil() as u64;
    Err(ShrinkError::TargetTooSmall {
        target_bytes,
        min_bytes,
    })
}

/// Total bitrate in kbit/s of the Opus re-encode of all audio tracks.
fn measure_opus(
    input: &Path,
    probe: &Probe,
    kbps_per_track: u32,
    cancel: &AtomicBool,
) -> Result<f64, ShrinkError> {
    let mut ictx = format::input(input)?;
    let tbs: Vec<Rational> = ictx.streams().map(|s| s.time_base()).collect();
    let mut pipes: Vec<Option<AudioReenc>> = (0..tbs.len()).map(|_| None).collect();
    for (n, &ai) in probe.audio.iter().enumerate() {
        let st = ictx
            .stream(ai)
            .ok_or_else(|| ShrinkError::BadInput("audio stream vanished".into()))?;
        pipes[ai] = Some(AudioReenc::open(
            st.parameters(),
            tbs[ai],
            probe.origin_ns,
            kbps_per_track,
            1 + n,
        )?);
    }
    let mut count = Counter(0);
    for (s, pkt) in ictx.packets() {
        if cancel.load(Ordering::Relaxed) {
            return Err(ShrinkError::Cancelled);
        }
        if let Some(Some(a)) = pipes.get_mut(s.index()) {
            a.send(&pkt, &mut count)?;
        }
    }
    for a in pipes.iter_mut().flatten() {
        a.finish(&mut count)?;
    }
    Ok(count.0 as f64 * 8.0 / probe.duration_s / 1000.0)
}

/// Rate control of the video encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rate {
    Vbr { kbps: u32 },
    Crf(u8),
}

/// Pass of a video encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pass {
    Single,
    First,
    Second,
}

/// FFmpeg options of the video encoder. Pure.
///
/// `stats` is the 2-pass stats file. Only software encoders use it.
pub fn video_options(
    backend: Backend,
    codec: Codec,
    rate: Rate,
    pass: Pass,
    high_efficiency: bool,
    gop: u32,
    stats: Option<&str>,
) -> EncoderOptions {
    let mut o: EncoderOptions = Vec::new();
    match backend {
        Backend::Software => {
            let preset = if high_efficiency { "slow" } else { "veryfast" };
            o.push(("preset", preset.into()));
            match rate {
                Rate::Vbr { kbps } => o.push(("b", format!("{kbps}k"))),
                Rate::Crf(c) => o.push(("crf", c.to_string())),
            }
            let key = if codec == Codec::Hevc {
                "x265-params"
            } else {
                "x264-params"
            };
            let mut params = Vec::new();
            if codec == Codec::Hevc {
                params.push("log-level=error".to_string());
            }
            match (pass, stats) {
                (Pass::First, Some(s)) => params.push(format!("pass=1:stats={s}")),
                (Pass::Second, Some(s)) => params.push(format!("pass=2:stats={s}")),
                _ => {}
            }
            if !params.is_empty() {
                o.push((key, params.join(":")));
            }
        }
        Backend::Nvenc => {
            o.push(("preset", if high_efficiency { "p7" } else { "p5" }.into()));
            o.push(("tune", "hq".into()));
            o.push(("rc", "vbr".into()));
            match rate {
                Rate::Vbr { kbps } => {
                    o.push(("b", format!("{kbps}k")));
                    o.push(("maxrate", format!("{}k", kbps + kbps / 4)));
                    o.push(("bufsize", format!("{}k", kbps * 2)));
                }
                Rate::Crf(c) => {
                    o.push(("cq", c.to_string()));
                    o.push(("b", "0".into()));
                }
            }
            let mp = if high_efficiency { "fullres" } else { "qres" };
            o.push(("multipass", mp.into()));
            o.push(("spatial-aq", "1".into()));
        }
        Backend::Vaapi => match rate {
            Rate::Vbr { kbps } => {
                o.push(("rc_mode", "VBR".into()));
                o.push(("b", format!("{kbps}k")));
                o.push(("maxrate", format!("{}k", kbps + kbps / 4)));
            }
            Rate::Crf(c) => {
                o.push(("rc_mode", "CQP".into()));
                let key = if codec == Codec::Av1 {
                    "global_quality"
                } else {
                    "qp"
                };
                o.push((key, c.to_string()));
            }
        },
    }
    o.push(("g", gop.to_string()));
    o
}

/// Settings of one shrink job.
#[derive(Debug, Clone)]
pub struct ShrinkOptions {
    pub target: ShrinkTarget,
    /// MP4 by default, for sharing.
    pub container: Container,
    /// Picks the encoder backend and codec order.
    pub profile: GpuProfile,
    pub backend: BackendPreference,
    /// The slower pass: NVENC `fullres` and p7, software preset slow.
    pub high_efficiency: bool,
}

impl ShrinkOptions {
    pub fn new(profile: GpuProfile, target: ShrinkTarget) -> Self {
        Self {
            target,
            container: Container::Mp4,
            profile,
            backend: BackendPreference::Auto,
            high_efficiency: false,
        }
    }
}

/// What a finished job did.
#[derive(Debug, Clone, PartialEq)]
pub struct ShrinkReport {
    pub output_bytes: u64,
    pub encoder: &'static str,
    pub two_pass: bool,
    /// Video re-encodes after the output was over the size target.
    pub retries: u32,
    /// `None` in CRF mode.
    pub plan: Option<BitratePlan>,
}

/// Facts about the input from one demux scan.
struct Probe {
    duration_s: f64,
    /// Start of the earliest stream, in ns. Output times start at 0.
    origin_ns: i64,
    video: usize,
    fps: Rational,
    /// Padding the container marks on the coded video picture.
    crop: Crop,
    /// Packet bytes of each stream.
    bytes: Vec<u64>,
    audio: Vec<usize>,
}

const NS: Rational = Rational(1, 1_000_000_000);

/// Pixels to cut from the coded picture: the container frame cropping.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Crop {
    top: u32,
    bottom: u32,
    left: u32,
    right: u32,
}

impl Crop {
    /// Read the frame-cropping side data of stream parameters.
    fn from_parameters(par: &codec::Parameters) -> Self {
        use ff::ffi::AVPacketSideDataType::AV_PKT_DATA_FRAME_CROPPING;
        // SAFETY: `as_ptr` gives the valid `AVCodecParameters` of `par`.
        // `coded_side_data` points to `nb_coded_side_data` entries, and each
        // `data` points to `size` valid bytes.
        unsafe {
            let p = par.as_ptr();
            if (*p).coded_side_data.is_null() {
                return Self::default();
            }
            let list = std::slice::from_raw_parts(
                (*p).coded_side_data,
                usize::try_from((*p).nb_coded_side_data).unwrap_or(0),
            );
            for sd in list {
                if sd.type_ == AV_PKT_DATA_FRAME_CROPPING && sd.size >= 16 && !sd.data.is_null() {
                    let d = std::slice::from_raw_parts(sd.data, 16);
                    let n = |i: usize| u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
                    // Layout: top, bottom, left, right.
                    return Self {
                        top: n(0),
                        bottom: n(4),
                        left: n(8),
                        right: n(12),
                    };
                }
            }
        }
        Self::default()
    }

    fn is_none(self) -> bool {
        self == Self::default()
    }

    /// Size left after the crop, or `None` when nothing is left.
    fn apply_to(self, width: u32, height: u32) -> Option<(u32, u32)> {
        let w = width.checked_sub(self.left.checked_add(self.right)?)?;
        let h = height.checked_sub(self.top.checked_add(self.bottom)?)?;
        (w > 0 && h > 0).then_some((w, h))
    }
}

fn scan(input: &Path) -> Result<Probe, ShrinkError> {
    let mut ictx = format::input(input)?;
    let video = ictx
        .streams()
        .best(media::Type::Video)
        .ok_or_else(|| ShrinkError::BadInput("no video stream".into()))?;
    let crop = Crop::from_parameters(&video.parameters());
    let (video_idx, fps) = {
        let f = video.avg_frame_rate();
        let f = if f.numerator() > 0 && f.denominator() > 0 {
            f
        } else {
            let r = video.rate();
            if r.numerator() > 0 && r.denominator() > 0 {
                r
            } else {
                Rational(30, 1)
            }
        };
        (video.index(), f)
    };
    let n = ictx.nb_streams() as usize;
    let tbs: Vec<Rational> = ictx.streams().map(|s| s.time_base()).collect();
    let audio: Vec<usize> = ictx
        .streams()
        .filter(|s| s.parameters().medium() == media::Type::Audio)
        .map(|s| s.index())
        .collect();
    let container_us = ictx.duration();
    let mut bytes = vec![0u64; n];
    let mut first = i64::MAX;
    let mut last = i64::MIN;
    for (s, pkt) in ictx.packets() {
        let i = s.index();
        if i != video_idx && !audio.contains(&i) {
            continue;
        }
        bytes[i] += pkt.size() as u64;
        if let Some(p) = pkt.pts().or(pkt.dts()) {
            let start = p.rescale(tbs[i], NS);
            first = first.min(start);
            last = last.max(start + pkt.duration().max(0).rescale(tbs[i], NS));
        }
    }
    let origin_ns = if first == i64::MAX {
        0
    } else {
        first.min(0).max(first)
    };
    let span_s = if last > first {
        (last - first) as f64 / 1e9
    } else {
        0.0
    };
    let duration_s = if container_us > 0 {
        container_us as f64 / 1e6
    } else {
        span_s
    };
    if duration_s <= 0.0 {
        return Err(ShrinkError::BadInput("no duration".into()));
    }
    Ok(Probe {
        duration_s,
        origin_ns,
        video: video_idx,
        fps,
        crop,
        bytes,
        audio,
    })
}

fn again(e: &ff::Error) -> bool {
    matches!(e, ff::Error::Other { errno } if *errno == ff::util::error::EAGAIN)
        || matches!(e, ff::Error::Eof)
}

/// The title and language of an input stream.
fn copied_metadata(ist: &format::stream::Stream<'_>) -> Dictionary<'static> {
    let mut d = Dictionary::new();
    for (k, v) in ist.metadata().iter() {
        if k.eq_ignore_ascii_case("title") || k.eq_ignore_ascii_case("language") {
            d.set(&k.to_ascii_lowercase(), v);
        }
    }
    d
}

/// Output file with its stream time bases (known after the header).
struct Out {
    octx: format::context::Output,
    tb: Vec<Rational>,
}

/// Where encoded audio packets go.
trait PacketSink {
    fn write_encoded(&mut self, p: &EncodedPacket) -> Result<(), ShrinkError>;
}

/// Counts the bytes of encoded packets.
struct Counter(u64);

impl PacketSink for Counter {
    fn write_encoded(&mut self, p: &EncodedPacket) -> Result<(), ShrinkError> {
        self.0 += p.data.len() as u64;
        Ok(())
    }
}

impl PacketSink for Out {
    fn write_encoded(&mut self, p: &EncodedPacket) -> Result<(), ShrinkError> {
        let mut pkt = ff::Packet::copy(&p.data);
        pkt.set_pts(Some(p.pts));
        pkt.set_dts(Some(p.dts));
        pkt.set_duration(p.duration);
        if p.keyframe {
            pkt.set_flags(ff::packet::Flags::KEY);
        }
        pkt.set_stream(p.stream_index);
        pkt.rescale_ts(Rational(1, TIME_BASE_DEN), self.tb[p.stream_index]);
        pkt.write_interleaved(&mut self.octx)?;
        Ok(())
    }
}

/// Video: decoder, scaler and encoder.
struct VideoPipe {
    dec: decoder::Video,
    enc: encoder::Video,
    /// The scaler and the input (format, width, height) it was built for.
    scaler: Option<((Pixel, u32, u32), scaling::Context)>,
    in_tb: Rational,
    origin_pts: i64,
    width: u32,
    height: u32,
    fmt: Pixel,
    /// Container crop and the coded size it applies to.
    crop: Crop,
    coded: (u32, u32),
    /// Time of the last frame in ns, for progress.
    last_ns: i64,
}

impl VideoPipe {
    fn send(&mut self, pkt: &ff::Packet, out: &mut Option<Out>) -> Result<(), ShrinkError> {
        self.dec.send_packet(pkt)?;
        self.drain_dec(out)
    }

    fn finish(&mut self, out: &mut Option<Out>) -> Result<(), ShrinkError> {
        self.dec.send_eof()?;
        self.drain_dec(out)?;
        self.enc.send_eof()?;
        self.drain_enc(out)
    }

    fn drain_dec(&mut self, out: &mut Option<Out>) -> Result<(), ShrinkError> {
        let mut f = frame::Video::empty();
        loop {
            match self.dec.receive_frame(&mut f) {
                Ok(()) => self.encode(&mut f, out)?,
                Err(e) if again(&e) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Cut the container padding from a decoded frame. A frame of another
    /// size is left alone: the decoder has cropped it already. Returns
    /// whether the frame changed. The cropped planes may be unaligned, so
    /// the caller sends such a frame through the scaler.
    fn cut_padding(&self, f: &mut frame::Video) -> Result<bool, ShrinkError> {
        if self.crop.is_none() || (f.width(), f.height()) != self.coded {
            return Ok(false);
        }
        // SAFETY: `as_mut_ptr` gives the valid `AVFrame` that `f` owns. The
        // crop fields are plain integers. `av_frame_apply_cropping` only
        // moves the plane pointers inside the frame buffers.
        let r = unsafe {
            let p = f.as_mut_ptr();
            (*p).crop_top = self.crop.top as usize;
            (*p).crop_bottom = self.crop.bottom as usize;
            (*p).crop_left = self.crop.left as usize;
            (*p).crop_right = self.crop.right as usize;
            ff::ffi::av_frame_apply_cropping(p, ff::ffi::AV_FRAME_CROP_UNALIGNED as i32)
        };
        if r < 0 {
            return Err(ff::Error::from(r).into());
        }
        Ok(true)
    }

    fn encode(&mut self, f: &mut frame::Video, out: &mut Option<Out>) -> Result<(), ShrinkError> {
        let ts = f.timestamp().or(f.pts()).unwrap_or(0);
        self.last_ns = ts.rescale(self.in_tb, NS) - self.origin_pts.rescale(self.in_tb, NS);
        let pts = (ts - self.origin_pts).rescale(self.in_tb, ENC_TB);
        let cropped = self.cut_padding(f)?;
        let same = !cropped
            && f.format() == self.fmt
            && f.width() == self.width
            && f.height() == self.height;
        if same {
            f.set_pts(Some(pts));
            // The decoder picture type would force the frame type.
            f.set_kind(ff::picture::Type::None);
            self.enc.send_frame(&*f)?;
        } else {
            let key = (f.format(), f.width(), f.height());
            if self.scaler.as_ref().is_none_or(|(k, _)| *k != key) {
                let ctx = scaling::Context::get(
                    key.0,
                    key.1,
                    key.2,
                    self.fmt,
                    self.width,
                    self.height,
                    scaling::Flags::BILINEAR,
                )?;
                self.scaler = Some((key, ctx));
            }
            let mut dst = frame::Video::empty();
            if let Some((_, s)) = self.scaler.as_mut() {
                s.run(f, &mut dst)?;
            }
            dst.set_pts(Some(pts));
            self.enc.send_frame(&dst)?;
        }
        self.drain_enc(out)
    }

    fn drain_enc(&mut self, out: &mut Option<Out>) -> Result<(), ShrinkError> {
        let mut pkt = ff::Packet::empty();
        loop {
            match self.enc.receive_packet(&mut pkt) {
                Ok(()) => {
                    if let Some(o) = out {
                        pkt.set_stream(0);
                        pkt.rescale_ts(ENC_TB, o.tb[0]);
                        pkt.write_interleaved(&mut o.octx)?;
                    }
                }
                Err(e) if again(&e) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// An output frame for the resampler, with room for `samples` frames.
/// The resampler needs a configured frame: it never allocates by itself.
fn out_frame(samples: usize) -> frame::Audio {
    let mut f = frame::Audio::new(
        Sample::F32(SampleType::Packed),
        samples,
        ChannelLayout::STEREO,
    );
    f.set_rate(AUDIO_RATE as u32);
    f
}

/// Audio track that goes through the Opus encoder.
struct AudioReenc {
    dec: decoder::Audio,
    rs: Option<resampling::Context>,
    enc: AudioEncoder,
    pending: Vec<f32>,
    /// Time of the first pending sample in ns.
    next_ns: Option<i64>,
    in_tb: Rational,
    origin_ns: i64,
}

impl AudioReenc {
    fn open(
        params: ff::codec::Parameters,
        in_tb: Rational,
        origin_ns: i64,
        kbps: u32,
        out_index: usize,
    ) -> Result<Self, ShrinkError> {
        let dec = codec::context::Context::from_parameters(params)?
            .decoder()
            .audio()?;
        let enc = AudioEncoder::open(kbps * 1000, out_index, &format!("Track {out_index}"))?;
        Ok(Self {
            dec,
            rs: None,
            enc,
            pending: Vec::new(),
            next_ns: None,
            in_tb,
            origin_ns,
        })
    }

    fn send(&mut self, pkt: &ff::Packet, out: &mut dyn PacketSink) -> Result<(), ShrinkError> {
        self.dec.send_packet(pkt)?;
        self.drain_dec(out)
    }

    fn drain_dec(&mut self, out: &mut dyn PacketSink) -> Result<(), ShrinkError> {
        let mut f = frame::Audio::empty();
        loop {
            match self.dec.receive_frame(&mut f) {
                Ok(()) => self.push(&mut f, out)?,
                Err(e) if again(&e) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn push(&mut self, f: &mut frame::Audio, out: &mut dyn PacketSink) -> Result<(), ShrinkError> {
        if self.next_ns.is_none() {
            let ts = f
                .timestamp()
                .or(f.pts())
                .unwrap_or(0)
                .rescale(self.in_tb, NS);
            self.next_ns = Some((ts - self.origin_ns).max(0));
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
        self.encode_blocks(out, false)
    }

    fn take(&mut self, conv: &frame::Audio) {
        if conv.samples() > 0 {
            let s = conv.plane::<f32>(0);
            self.pending
                .extend_from_slice(&s[..conv.samples() * AUDIO_CHANNELS]);
        }
    }

    fn encode_blocks(&mut self, out: &mut dyn PacketSink, pad: bool) -> Result<(), ShrinkError> {
        let block = AUDIO_FRAME * AUDIO_CHANNELS;
        if pad && !self.pending.is_empty() && !self.pending.len().is_multiple_of(block) {
            let n = block - self.pending.len() % block;
            self.pending.extend(std::iter::repeat_n(0.0, n));
        }
        let mut done = 0;
        while self.pending.len() - done >= block {
            let ns = self.next_ns.unwrap_or(0);
            for p in self.enc.encode(ns, &self.pending[done..done + block])? {
                out.write_encoded(&p)?;
            }
            self.next_ns = Some(ns + 1_000_000_000 * AUDIO_FRAME as i64 / i64::from(AUDIO_RATE));
            done += block;
        }
        self.pending.drain(..done);
        Ok(())
    }

    fn finish(&mut self, out: &mut dyn PacketSink) -> Result<(), ShrinkError> {
        self.dec.send_eof()?;
        self.drain_dec(out)?;
        while let Some(rs) = self.rs.as_mut() {
            let mut conv = out_frame(4096);
            rs.flush(&mut conv)?;
            if conv.samples() == 0 {
                break;
            }
            self.take(&conv);
        }
        self.encode_blocks(out, true)?;
        for p in self.enc.finish()? {
            out.write_encoded(&p)?;
        }
        Ok(())
    }
}

enum AudioPipe {
    Copy { in_tb: Rational },
    Opus(Box<AudioReenc>),
}

/// Temporary directory for the 2-pass stats. It goes away on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, ShrinkError> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let p = std::env::temp_dir().join(format!("revry-shrink-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&p).map_err(|e| ShrinkError::BadInput(format!("temp dir: {e}")))?;
        Ok(Self(p))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Keys that set rate control or quality. `with_rate` removes them from a
/// candidate option set, so the set cannot fight the job rate control.
const RATE_KEYS: [&str; 12] = [
    "rc",
    "rc_mode",
    "qp",
    "cq",
    "crf",
    "b",
    "maxrate",
    "bufsize",
    "global_quality",
    "multipass",
    "preset",
    "tune",
];

/// A candidate option set with the Shrink rate control on top. Pure.
///
/// The candidate set keeps its other keys, for example `bf` of the full
/// VA-API set. The keys in `job` replace the keys of the same name.
fn with_rate(set: &EncoderOptions, job: EncoderOptions) -> EncoderOptions {
    let mut out: EncoderOptions = set
        .iter()
        .filter(|(k, _)| !RATE_KEYS.contains(k) && !job.iter().any(|(j, _)| j == k))
        .cloned()
        .collect();
    out.extend(job);
    out
}

fn open_video(
    c: &Candidate,
    options: &EncoderOptions,
    width: u32,
    height: u32,
    fps: Rational,
    fmt: Pixel,
) -> Result<encoder::Video, ff::Error> {
    let codec = encoder::find_by_name(c.encoder).ok_or(ff::Error::EncoderNotFound)?;
    let mut enc = codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()?;
    enc.set_width(width);
    enc.set_height(height);
    enc.set_format(fmt);
    enc.set_time_base(ENC_TB);
    enc.set_frame_rate(Some(fps));
    enc.set_flags(codec::Flags::GLOBAL_HEADER);
    let mut dict = Dictionary::new();
    for (k, v) in options {
        dict.set(k, v);
    }
    enc.open_with(dict)
}

/// Progress of the job: the span of the current pass in 0..1.
struct Progress<'a> {
    cb: &'a mut dyn FnMut(f32),
    base: f32,
    span: f32,
    last: f32,
}

impl Progress<'_> {
    fn report(&mut self, fraction: f64) {
        let v = (self.base + self.span * fraction.clamp(0.0, 1.0) as f32).min(1.0);
        if v > self.last {
            self.last = v;
            (self.cb)(v);
        }
    }
}

/// One run over the input. Without `output` it is a stats pass: video
/// only, no file.
#[allow(clippy::too_many_arguments)]
fn run_pass(
    input: &Path,
    probe: &Probe,
    venc: encoder::Video,
    output: Option<(&Path, Container)>,
    audio: AudioPlan,
    vfmt: Pixel,
    cancel: &AtomicBool,
    prog: &mut Progress<'_>,
) -> Result<(), ShrinkError> {
    let mut ictx = format::input(input)?;
    let tbs: Vec<Rational> = ictx.streams().map(|s| s.time_base()).collect();
    let (mut vpipe, mut out, mut apipes) = {
        let vst = ictx
            .stream(probe.video)
            .ok_or_else(|| ShrinkError::BadInput("video stream vanished".into()))?;
        let dec = codec::context::Context::from_parameters(vst.parameters())?
            .decoder()
            .video()?;
        let (width, height) = (venc.width(), venc.height());
        let (dec_w, dec_h) = (dec.width(), dec.height());
        let vpipe = VideoPipe {
            dec,
            enc: venc,
            scaler: None,
            in_tb: tbs[probe.video],
            origin_pts: probe.origin_ns.rescale(NS, tbs[probe.video]),
            width,
            height,
            fmt: vfmt,
            crop: probe.crop,
            coded: (dec_w, dec_h),
            last_ns: 0,
        };
        let mut apipes: Vec<Option<AudioPipe>> = (0..tbs.len()).map(|_| None).collect();
        let out = match output {
            None => None,
            Some((path, container)) => {
                let mut octx = format::output_as(path, container_muxer(container))?;
                let mut ost = octx.add_stream(encoder::find(codec::Id::None))?;
                ost.set_parameters(codec::Parameters::from(&vpipe.enc));
                ost.set_metadata(copied_metadata(&vst));
                // SAFETY: `codecpar` is valid while the stream exists.
                unsafe {
                    (*ost.parameters().as_mut_ptr()).codec_tag = 0;
                }
                for &ai in &probe.audio {
                    let ast = ictx
                        .stream(ai)
                        .ok_or_else(|| ShrinkError::BadInput("audio stream vanished".into()))?;
                    let out_index = octx.nb_streams() as usize;
                    let mut ost = octx.add_stream(encoder::find(codec::Id::None))?;
                    match audio {
                        AudioPlan::Copy => {
                            ost.set_parameters(ast.parameters());
                            apipes[ai] = Some(AudioPipe::Copy { in_tb: tbs[ai] });
                        }
                        AudioPlan::Opus { kbps_per_track } => {
                            let enc = AudioReenc::open(
                                ast.parameters(),
                                tbs[ai],
                                probe.origin_ns,
                                kbps_per_track,
                                out_index,
                            )?;
                            ost.set_parameters(enc.enc.stream_params().parameters.clone());
                            apipes[ai] = Some(AudioPipe::Opus(Box::new(enc)));
                        }
                    }
                    ost.set_metadata(copied_metadata(&ast));
                    // SAFETY: as above.
                    unsafe {
                        (*ost.parameters().as_mut_ptr()).codec_tag = 0;
                    }
                }
                octx.write_header_with(container_header(container))?;
                let tb = octx.streams().map(|s| s.time_base()).collect();
                Some(Out { octx, tb })
            }
        };
        (vpipe, out, apipes)
    };
    // Output stream index of each input audio stream, in order.
    let out_index = |ai: usize| 1 + probe.audio.iter().position(|&a| a == ai).unwrap_or(0);
    let dur_ns = probe.duration_s * 1e9;

    for (s, mut pkt) in ictx.packets() {
        if cancel.load(Ordering::Relaxed) {
            return Err(ShrinkError::Cancelled);
        }
        let i = s.index();
        if i == probe.video {
            vpipe.send(&pkt, &mut out)?;
            prog.report(vpipe.last_ns as f64 / dur_ns);
        } else if let (Some(o), Some(pipe)) =
            (out.as_mut(), apipes.get_mut(i).and_then(Option::as_mut))
        {
            match pipe {
                AudioPipe::Copy { in_tb } => {
                    let off = probe.origin_ns.rescale(NS, *in_tb);
                    if let Some(p) = pkt.pts() {
                        pkt.set_pts(Some(p - off));
                    }
                    let dts = pkt.dts().or(pkt.pts());
                    pkt.set_dts(dts.map(|d| d - off).or(dts));
                    let oi = out_index(i);
                    pkt.set_stream(oi);
                    pkt.rescale_ts(*in_tb, o.tb[oi]);
                    pkt.set_position(-1);
                    pkt.write_interleaved(&mut o.octx)?;
                }
                AudioPipe::Opus(a) => a.send(&pkt, o)?,
            }
        }
    }
    vpipe.finish(&mut out)?;
    if let Some(o) = out.as_mut() {
        for pipe in apipes.iter_mut().flatten() {
            if let AudioPipe::Opus(a) = pipe {
                a.finish(o)?;
            }
        }
        o.octx.write_trailer()?;
    }
    Ok(())
}

fn container_muxer(c: Container) -> &'static str {
    match c {
        Container::Mkv => "matroska",
        Container::Mp4 => "mp4",
    }
}

fn container_header(c: Container) -> Dictionary<'static> {
    let mut d = Dictionary::new();
    if c == Container::Mp4 {
        // A finished file with the index at the start plays while it loads.
        d.set("movflags", "+faststart");
    }
    d
}

/// Candidates that Shrink can run, or the reason for each one it skips.
///
/// Shrink has software frames only, so it skips VA-API. It never falls
/// back to a software encoder in `Auto`.
fn usable(
    profile: &GpuProfile,
    preference: BackendPreference,
) -> Result<Vec<Candidate>, EncodeError> {
    let mut skipped = Vec::new();
    let mut out = Vec::new();
    for c in candidates(profile, u32::MAX, preference)? {
        if c.backend == Backend::Vaapi {
            // VA-API needs hardware frames. Shrink has software frames only.
            skipped.push(format!("{}: needs a hardware frames context", c.encoder));
        } else if encoder::find_by_name(c.encoder).is_none() {
            skipped.push(format!("{}: not in this FFmpeg build", c.encoder));
        } else {
            out.push(c);
        }
    }
    if out.is_empty() {
        if skipped.is_empty() {
            skipped.push("no candidate for this profile".into());
        }
        return Err(EncodeError::NoEncoder(skipped));
    }
    Ok(out)
}

/// Whether Shrink has an encoder for `profile`. A cheap check with no file
/// access: callers can reject a job up front. `false` for AMD and Intel
/// in `Auto`, because VA-API Shrink is not built yet.
pub fn has_encoder(profile: &GpuProfile, preference: BackendPreference) -> bool {
    init().is_ok() && usable(profile, preference).is_ok()
}

/// Shrink `input` into `output`.
///
/// `progress` gets values from 0.0 to 1.0. Set `cancel` to stop the job:
/// the result is `Cancelled`. A failed job never touches an existing
/// `output`: the job writes a temporary file and renames it on success.
pub fn shrink(
    input: &Path,
    output: &Path,
    opts: &ShrinkOptions,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<ShrinkReport, ShrinkError> {
    // Fail before any file is made when no encoder can run.
    init()?;
    usable(&opts.profile, opts.backend)?;
    // Write to a temporary file next to `output`. An existing `output` stays
    // until the job succeeds, and the rename replaces it in one step.
    let tmp = temp_output(output);
    let r = shrink_inner(input, &tmp, opts, progress, cancel).and_then(|report| {
        std::fs::rename(&tmp, output)
            .map_err(|e| ShrinkError::BadInput(format!("rename to {}: {e}", output.display())))?;
        Ok(report)
    });
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// A hidden temporary path in the folder of `output`. Same file system, so
/// the final rename is atomic.
fn temp_output(output: &Path) -> PathBuf {
    let name = output.file_name().map_or_else(
        || "shrink".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    output.with_file_name(format!(".{name}.{}.part", std::process::id()))
}

fn shrink_inner(
    input: &Path,
    output: &Path,
    opts: &ShrinkOptions,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<ShrinkReport, ShrinkError> {
    init()?;
    let probe = scan(input)?;
    let tracks = probe.audio.len();
    let audio_bytes: u64 = probe.audio.iter().map(|&i| probe.bytes[i]).sum();
    let (mut rate, audio, plan, size) = match opts.target {
        ShrinkTarget::SizeMb(mb) => {
            if !mb.is_finite() || mb <= 0.0 {
                return Err(ShrinkError::BadTarget(format!("{mb} MB")));
            }
            let target = (mb * MB) as u64;
            let copy_kbps = audio_bytes as f64 * 8.0 / probe.duration_s / 1000.0;
            let mut plan = plan_bitrate(target, probe.duration_s, copy_kbps, tracks)?;
            let mut audio_kbps = copy_kbps;
            if let AudioPlan::Opus { kbps_per_track } = plan.audio {
                audio_kbps = measure_opus(input, &probe, kbps_per_track, cancel)?;
                plan.video_kbps = video_kbps_after_audio(target, probe.duration_s, audio_kbps)?;
            }
            (
                Rate::Vbr {
                    kbps: plan.video_kbps,
                },
                plan.audio,
                Some(plan),
                Some((target, audio_kbps)),
            )
        }
        ShrinkTarget::Crf(c) => {
            if c > 51 {
                return Err(ShrinkError::BadTarget(format!("CRF {c}")));
            }
            (Rate::Crf(c), AudioPlan::Copy, None, None)
        }
    };
    let cands = usable(&opts.profile, opts.backend)?;
    let (cw, ch) = {
        let ictx = format::input(input)?;
        let st = ictx
            .stream(probe.video)
            .ok_or_else(|| ShrinkError::BadInput("video stream vanished".into()))?;
        let d = codec::context::Context::from_parameters(st.parameters())?
            .decoder()
            .video()?;
        // The output has the cropped size. 4:2:0 needs even sizes.
        let (w, h) = probe
            .crop
            .apply_to(d.width(), d.height())
            .ok_or_else(|| ShrinkError::BadInput("crop leaves no picture".into()))?;
        (w & !1, h & !1)
    };
    let gop = (probe.fps.numerator() as u32 * 2 / probe.fps.denominator().max(1) as u32).max(1);
    let tmp = TempDir::new()?;
    let stats = tmp.0.join("pass.log");
    let stats = stats.to_string_lossy().into_owned();
    let mut attempts = Vec::new();
    for c in &cands {
        let two_pass = c.backend == Backend::Software && matches!(rate, Rate::Vbr { .. });
        let fmt = match c.backend {
            Backend::Software => Pixel::YUV420P,
            Backend::Nvenc | Backend::Vaapi => Pixel::NV12,
        };
        let first_pass = if two_pass { Pass::First } else { Pass::Single };
        // The first option set that opens wins, as in `Encoder::open`.
        'sets: for set in &c.option_sets {
            let opts_for = |rate, pass| {
                with_rate(
                    set,
                    video_options(
                        c.backend,
                        c.codec,
                        rate,
                        pass,
                        opts.high_efficiency,
                        gop,
                        two_pass.then_some(stats.as_str()),
                    ),
                )
            };
            let mut prog = Progress {
                cb: progress,
                base: 0.0,
                span: 1.0,
                last: 0.0,
            };
            for (retry, &(base, span)) in TRY_SPANS.iter().enumerate() {
                let span = if size.is_some() { span } else { 1.0 };
                let o1 = opts_for(rate, first_pass);
                let venc = match open_video(c, &o1, cw, ch, probe.fps, fmt) {
                    Ok(v) => v,
                    Err(e) if retry == 0 => {
                        attempts.push(format!("{} {:?}: {e}", c.encoder, o1));
                        continue 'sets;
                    }
                    Err(e) => {
                        return Err(EncodeError::NoEncoder(vec![format!(
                            "{} retry: {e}",
                            c.encoder
                        )])
                        .into());
                    }
                };
                prog.base = base;
                prog.span = if two_pass { span / 2.0 } else { span };
                if two_pass {
                    run_pass(input, &probe, venc, None, audio, fmt, cancel, &mut prog)?;
                    prog.base = base + span / 2.0;
                    let o2 = opts_for(rate, Pass::Second);
                    let venc2 = open_video(c, &o2, cw, ch, probe.fps, fmt).map_err(|e| {
                        EncodeError::NoEncoder(vec![format!("{} pass 2: {e}", c.encoder)])
                    })?;
                    run_pass(
                        input,
                        &probe,
                        venc2,
                        Some((output, opts.container)),
                        audio,
                        fmt,
                        cancel,
                        &mut prog,
                    )?;
                } else {
                    run_pass(
                        input,
                        &probe,
                        venc,
                        Some((output, opts.container)),
                        audio,
                        fmt,
                        cancel,
                        &mut prog,
                    )?;
                }
                let output_bytes = std::fs::metadata(output).map_or(0, |m| m.len());
                // A size target is a hard limit. Encoders overshoot, so
                // encode the video again with a lower bitrate.
                if let (Some((target, audio_kbps)), Rate::Vbr { kbps }) = (size, rate)
                    && output_bytes > target
                {
                    let missed = ShrinkError::TargetMissed {
                        bytes: output_bytes,
                        target_bytes: target,
                    };
                    if retry == MAX_RETRIES {
                        return Err(missed);
                    }
                    let kbps =
                        retry_video_kbps(kbps, target, output_bytes, audio_kbps, probe.duration_s)
                            .ok_or(missed)?;
                    rate = Rate::Vbr { kbps };
                    continue;
                }
                (prog.cb)(1.0);
                return Ok(ShrinkReport {
                    output_bytes,
                    encoder: c.encoder,
                    two_pass,
                    retries: retry as u32,
                    plan,
                });
            }
        }
    }
    Err(EncodeError::NoEncoder(attempts).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEN_MB: u64 = 10_000_000;

    #[test]
    fn presets_map_to_targets() {
        assert_eq!(
            ShrinkPreset::Discord10Mb.target(),
            ShrinkTarget::SizeMb(10.0)
        );
        assert_eq!(ShrinkPreset::Mb25.target(), ShrinkTarget::SizeMb(25.0));
        assert_eq!(ShrinkPreset::Mb50.target(), ShrinkTarget::SizeMb(50.0));
        assert_eq!(ShrinkPreset::CustomCrf(28).target(), ShrinkTarget::Crf(28));
    }

    #[test]
    fn retry_bitrate_scales_the_video_part() {
        // 60 s, 128 kbit/s audio = 960 000 bytes. Target 10 MB.
        // Video was 4 000 kbit/s = 30 000 000 bytes and gave 10.6 MB.
        let other = 960_000.0;
        let actual = 10_600_000;
        let k = retry_video_kbps(4000, 10_000_000, actual, 128.0, 60.0).unwrap();
        let expect = 4000.0 * (9_500_000.0 - other) / (actual as f64 - other);
        assert_eq!(k, expect as u32);
        assert!(k < 4000);
        // The new size estimate stays under the target.
        let est = other + (actual as f64 - other) * f64::from(k) / 4000.0;
        assert!(est <= 10_000_000.0 * RETRY_MARGIN + 1.0);
        // Below the floor: no retry.
        assert_eq!(retry_video_kbps(160, 1_000_000, 2_000_000, 0.0, 60.0), None);
    }

    #[test]
    fn copy_audio_when_it_fits() {
        // 60 s, budget 1293 kbit/s, audio 128 kbit/s.
        let p = plan_bitrate(TEN_MB, 60.0, 128.0, 1).unwrap();
        assert_eq!(p.audio, AudioPlan::Copy);
        assert_eq!(p.video_kbps, 1165);
    }

    #[test]
    fn reencode_audio_when_copy_is_too_big() {
        // 4 tracks at 128 kbit/s are 512 kbit/s, over a quarter of 1293.
        let p = plan_bitrate(TEN_MB, 60.0, 512.0, 4).unwrap();
        assert_eq!(p.audio, AudioPlan::Opus { kbps_per_track: 48 });
        assert_eq!(p.video_kbps, 1293 - 192);
    }

    #[test]
    fn no_audio_gives_all_to_video() {
        let p = plan_bitrate(TEN_MB, 60.0, 0.0, 0).unwrap();
        assert_eq!(p.audio, AudioPlan::Copy);
        assert_eq!(p.video_kbps, 1293);
    }

    #[test]
    fn impossible_target_is_an_error() {
        // 1 MB for 600 s is about 13 kbit/s.
        match plan_bitrate(1_000_000, 600.0, 128.0, 1) {
            Err(ShrinkError::TargetTooSmall {
                target_bytes,
                min_bytes,
            }) => {
                assert_eq!(target_bytes, 1_000_000);
                assert!(min_bytes > target_bytes);
            }
            other => panic!("{other:?}"),
        }
        assert!(plan_bitrate(TEN_MB, 0.0, 0.0, 0).is_err());
    }

    #[test]
    fn with_rate_replaces_rate_keys_and_keeps_the_rest() {
        let set: EncoderOptions = vec![
            ("rc_mode", "CQP".into()),
            ("qp", "24".into()),
            ("g", "120".into()),
            ("bf", "1".into()),
        ];
        let job = video_options(
            Backend::Vaapi,
            Codec::Hevc,
            Rate::Vbr { kbps: 800 },
            Pass::Single,
            false,
            60,
            None,
        );
        let o = with_rate(&set, job);
        assert_eq!(get(&o, "rc_mode"), Some("VBR"));
        assert_eq!(get(&o, "qp"), None);
        assert_eq!(get(&o, "bf"), Some("1"));
        assert_eq!(get(&o, "g"), Some("60"));
        assert_eq!(o.iter().filter(|(k, _)| *k == "g").count(), 1);
    }

    fn get<'a>(o: &'a EncoderOptions, k: &str) -> Option<&'a str> {
        o.iter().find(|(key, _)| *key == k).map(|(_, v)| v.as_str())
    }

    #[test]
    fn nvenc_fast_and_slow_pass() {
        let r = Rate::Vbr { kbps: 1000 };
        let fast = video_options(
            Backend::Nvenc,
            Codec::Hevc,
            r,
            Pass::Single,
            false,
            60,
            None,
        );
        assert_eq!(get(&fast, "multipass"), Some("qres"));
        assert_eq!(get(&fast, "rc"), Some("vbr"));
        assert_eq!(get(&fast, "b"), Some("1000k"));
        assert_eq!(get(&fast, "maxrate"), Some("1250k"));
        assert_eq!(get(&fast, "bufsize"), Some("2000k"));
        let slow = video_options(Backend::Nvenc, Codec::Hevc, r, Pass::Single, true, 60, None);
        assert_eq!(get(&slow, "multipass"), Some("fullres"));
        assert_eq!(get(&slow, "preset"), Some("p7"));
    }

    #[test]
    fn vaapi_and_software_options() {
        let r = Rate::Vbr { kbps: 800 };
        let v = video_options(
            Backend::Vaapi,
            Codec::H264,
            r,
            Pass::Single,
            false,
            60,
            None,
        );
        assert_eq!(get(&v, "rc_mode"), Some("VBR"));
        assert_eq!(get(&v, "multipass"), None);
        let c = video_options(
            Backend::Vaapi,
            Codec::Av1,
            Rate::Crf(30),
            Pass::Single,
            false,
            60,
            None,
        );
        assert_eq!(get(&c, "rc_mode"), Some("CQP"));
        assert_eq!(get(&c, "global_quality"), Some("30"));
        let s = video_options(
            Backend::Software,
            Codec::H264,
            r,
            Pass::Second,
            false,
            60,
            Some("/t/p.log"),
        );
        assert_eq!(get(&s, "x264-params"), Some("pass=2:stats=/t/p.log"));
        let s = video_options(
            Backend::Software,
            Codec::H264,
            Rate::Crf(23),
            Pass::Single,
            false,
            60,
            None,
        );
        assert_eq!(get(&s, "crf"), Some("23"));
        assert_eq!(get(&s, "x264-params"), None);
    }
}
