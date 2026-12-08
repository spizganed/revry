//! Revry encode: encoder backends, the replay ring buffer and the
//! stream-copy remuxer. It uses the system FFmpeg libraries through
//! `ffmpeg-next` (see `docs/adr/004-ffmpeg-libraries.md`).

pub mod audio;
pub mod backend;
pub mod buffer;
pub mod encoder;
pub mod frame;
pub mod mux;
pub mod shrink;

use std::fmt;
use std::sync::OnceLock;

pub use audio::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, AudioEncoder, DEFAULT_AUDIO_BITRATE};
pub use backend::{Backend, BackendPreference, Candidate, Codec, candidates};
pub use buffer::{ReplayBuffer, Snapshot};
pub use encoder::Encoder;
pub use frame::{EncodedPacket, PixelFormat, Plane, TIME_BASE_DEN, VideoFrame};
pub use mux::{Container, RemuxOptions, mute_tracks, remux, save, save_mkv, trim};
pub use shrink::{
    AudioPlan, BitratePlan, ShrinkError, ShrinkOptions, ShrinkPreset, ShrinkReport, ShrinkTarget,
    plan_bitrate, shrink,
};

/// Codec parameters and time base of one stream, for the muxer.
#[derive(Clone)]
pub struct StreamParams {
    pub parameters: ffmpeg_next::codec::Parameters,
    /// Time base of the packets of this stream.
    pub time_base: ffmpeg_next::Rational,
    /// Track name in the container (for example "Game"). Audio tracks
    /// also get the language `und`.
    pub title: Option<String>,
}

impl fmt::Debug for StreamParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamParams")
            .field("codec", &self.parameters.id())
            .field("time_base", &self.time_base)
            .field("title", &self.title)
            .finish()
    }
}

/// Encode error.
#[derive(Debug)]
pub enum EncodeError {
    Ffmpeg(ffmpeg_next::Error),
    /// No candidate opened. One line for each attempt.
    NoEncoder(Vec<String>),
    Profile(String),
    BadFrame(String),
    UnknownStream(usize),
    BadRange(i64, i64),
    /// Nothing to write.
    Empty,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ffmpeg(e) => write!(f, "ffmpeg: {e}"),
            Self::NoEncoder(a) => write!(f, "no encoder opened: {}", a.join("; ")),
            Self::Profile(m) => write!(f, "bad profile: {m}"),
            Self::BadFrame(m) => write!(f, "bad frame: {m}"),
            Self::UnknownStream(i) => write!(f, "packet for unknown stream {i}"),
            Self::BadRange(a, b) => write!(f, "bad range {a}..{b} ns"),
            Self::Empty => write!(f, "nothing to write"),
        }
    }
}

impl std::error::Error for EncodeError {}

impl From<ffmpeg_next::Error> for EncodeError {
    fn from(e: ffmpeg_next::Error) -> Self {
        Self::Ffmpeg(e)
    }
}

/// Initialize FFmpeg once.
fn init() -> Result<(), EncodeError> {
    static INIT: OnceLock<Result<(), ffmpeg_next::Error>> = OnceLock::new();
    (*INIT.get_or_init(ffmpeg_next::init)).map_err(EncodeError::from)
}
