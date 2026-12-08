//! Opus audio encoder on FFmpeg `libopus`.

use std::sync::Arc;

use ff::format::Sample;
use ff::format::sample::Type as SampleType;
use ff::{ChannelLayout, Dictionary, Rational, Rescale, codec, encoder, frame};
use ffmpeg_next as ff;

use crate::frame::{EncodedPacket, TIME_BASE_DEN};
use crate::{EncodeError, StreamParams, init};

/// Sample rate of the audio input and of the Opus stream.
pub const AUDIO_RATE: i32 = 48_000;
/// Interleaved input channels.
pub const AUDIO_CHANNELS: usize = 2;
/// Frames in one input block: 20 ms.
pub const AUDIO_FRAME: usize = 960;
/// Default bitrate of one track in bit/s.
pub const DEFAULT_AUDIO_BITRATE: u32 = 128_000;

/// An open Opus encoder for one track.
///
/// Input: blocks of `AUDIO_FRAME` interleaved F32 stereo frames at 48 kHz.
/// Output: packets with times in microseconds, like the video packets, so
/// the replay buffer compares times of all streams directly.
pub struct AudioEncoder {
    enc: encoder::Audio,
    stream_index: usize,
    params: StreamParams,
}

fn sample_tb() -> Rational {
    Rational(1, AUDIO_RATE)
}

impl AudioEncoder {
    /// Open libopus. `stream_index` goes into each packet; `title` goes
    /// into the container track name.
    pub fn open(bitrate: u32, stream_index: usize, title: &str) -> Result<Self, EncodeError> {
        init()?;
        let codec = encoder::find_by_name("libopus").ok_or(ff::Error::EncoderNotFound)?;
        let mut enc = codec::context::Context::new_with_codec(codec)
            .encoder()
            .audio()?;
        enc.set_rate(AUDIO_RATE);
        enc.set_channel_layout(ChannelLayout::STEREO);
        enc.set_format(Sample::F32(SampleType::Packed));
        enc.set_bit_rate(bitrate as usize);
        enc.set_time_base(sample_tb());
        // The Opus header goes to extradata. Matroska needs it there.
        enc.set_flags(codec::Flags::GLOBAL_HEADER);
        let mut dict = Dictionary::new();
        dict.set("frame_duration", "20");
        dict.set("application", "audio");
        let enc = enc.open_with(dict)?;
        let params = StreamParams {
            parameters: codec::Parameters::from(&enc),
            time_base: Rational(1, TIME_BASE_DEN),
            title: Some(title.to_string()),
        };
        Ok(Self {
            enc,
            stream_index,
            params,
        })
    }

    /// Stream parameters for the muxer.
    pub fn stream_params(&self) -> &StreamParams {
        &self.params
    }

    /// Encode one block. `pts_ns` is the time of its first frame on the
    /// clock of the video frames.
    pub fn encode(
        &mut self,
        pts_ns: i64,
        samples: &[f32],
    ) -> Result<Vec<EncodedPacket>, EncodeError> {
        if samples.len() != AUDIO_FRAME * AUDIO_CHANNELS {
            return Err(EncodeError::BadFrame(format!(
                "audio block has {} samples, needs {}",
                samples.len(),
                AUDIO_FRAME * AUDIO_CHANNELS
            )));
        }
        let mut f = frame::Audio::new(
            Sample::F32(SampleType::Packed),
            AUDIO_FRAME,
            ChannelLayout::STEREO,
        );
        f.set_rate(AUDIO_RATE as u32);
        let dst = f.data_mut(0);
        for (d, s) in dst.chunks_exact_mut(4).zip(samples) {
            d.copy_from_slice(&s.to_le_bytes());
        }
        f.set_pts(Some(
            pts_ns.rescale(Rational(1, 1_000_000_000), sample_tb()),
        ));
        self.enc.send_frame(&f)?;
        self.drain()
    }

    /// Flush the encoder at end of stream.
    pub fn finish(&mut self) -> Result<Vec<EncodedPacket>, EncodeError> {
        self.enc.send_eof()?;
        self.drain()
    }

    fn drain(&mut self) -> Result<Vec<EncodedPacket>, EncodeError> {
        let us = Rational(1, TIME_BASE_DEN);
        let mut out = Vec::new();
        let mut pkt = ff::Packet::empty();
        loop {
            match self.enc.receive_packet(&mut pkt) {
                Ok(()) => {
                    let pts = pkt.pts().unwrap_or(0).rescale(sample_tb(), us);
                    let duration = match pkt.duration() {
                        0 => AUDIO_FRAME as i64,
                        d => d,
                    }
                    .rescale(sample_tb(), us);
                    out.push(EncodedPacket {
                        stream_index: self.stream_index,
                        data: Arc::from(pkt.data().unwrap_or_default()),
                        pts,
                        dts: pkt.dts().map_or(pts, |d| d.rescale(sample_tb(), us)),
                        duration,
                        // Every Opus packet decodes on its own.
                        keyframe: true,
                    });
                }
                Err(ff::Error::Other { errno }) if errno == ff::util::error::EAGAIN => break,
                Err(ff::Error::Eof) => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(out)
    }
}
