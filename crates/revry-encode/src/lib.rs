//! Revry encode: encoder backends, the replay ring buffer and the
//! stream-copy remuxer. It uses the system FFmpeg libraries through
//! `ffmpeg-next` (see `docs/adr/004-ffmpeg-libraries.md`).

pub mod audio;
mod av1;
pub mod backend;
pub mod buffer;
pub mod edit;
pub mod encoder;
pub mod frame;
pub mod gpu;
pub mod mux;
pub mod probe;
pub mod shrink;

use std::fmt;
use std::sync::OnceLock;

pub use audio::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, AudioEncoder, DEFAULT_AUDIO_BITRATE};
pub use backend::{Backend, BackendPreference, Candidate, Codec, candidates};
pub use buffer::{ReplayBuffer, Snapshot};
pub use edit::{ExportError, ExportOptions, TrackEdit, export};
pub use encoder::Encoder;
pub use frame::{EncodedPacket, PixelFormat, Plane, TIME_BASE_DEN, VideoFrame};
pub use gpu::{GpuFrame, Importer};
pub use mux::{Container, RemuxOptions, mute_tracks, remux, save, save_mkv, trim};
pub use probe::probe;
pub use shrink::{
    AudioPlan, BitratePlan, ShrinkError, ShrinkOptions, ShrinkPreset, ShrinkReport, ShrinkTarget,
    has_encoder, plan_bitrate, shrink,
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

impl StreamParams {
    /// Mark the right `right` columns and the bottom `bottom` rows of the
    /// coded picture as padding.
    ///
    /// The coded size grows by these amounts. A frame-cropping side data
    /// entry tells the muxer to write the crop (Matroska `PixelCrop*`,
    /// MP4 `clap`). Players then show the original size. An unset sample
    /// aspect ratio becomes 1:1, so the cropped picture is not stretched.
    pub fn set_crop(&mut self, right: u32, bottom: u32) -> Result<(), EncodeError> {
        use ffmpeg_next::ffi;
        if right == 0 && bottom == 0 {
            return Ok(());
        }
        // Side data layout: top, bottom, left, right as u32 LE.
        let mut data = [0u8; 16];
        data[4..8].copy_from_slice(&bottom.to_le_bytes());
        data[12..16].copy_from_slice(&right.to_le_bytes());
        // SAFETY: `as_mut_ptr` gives the valid `AVCodecParameters` that this
        // value owns. `av_packet_side_data_new` allocates 16 bytes in its
        // side data list, and we fill exactly 16.
        unsafe {
            let par = self.parameters.as_mut_ptr();
            let sd = ffi::av_packet_side_data_new(
                &mut (*par).coded_side_data,
                &mut (*par).nb_coded_side_data,
                ffi::AVPacketSideDataType::AV_PKT_DATA_FRAME_CROPPING,
                data.len(),
                0,
            );
            if sd.is_null() {
                return Err(ffmpeg_next::Error::from(ffi::AVERROR(ffi::ENOMEM)).into());
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), (*sd).data, data.len());
            (*par).width += right as i32;
            (*par).height += bottom as i32;
            let sar = (*par).sample_aspect_ratio;
            if sar.num <= 0 || sar.den <= 0 {
                (*par).sample_aspect_ratio = ffi::AVRational { num: 1, den: 1 };
            }
        }
        Ok(())
    }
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
    /// A hardware frame or context step failed.
    Hw(String),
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
            Self::Hw(m) => write!(f, "hardware frames: {m}"),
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
