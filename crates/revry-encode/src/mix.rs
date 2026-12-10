//! Mix of the audio tracks of a clip into one stereo Opus track.
//!
//! Each track goes through its decoder and a resampler to 48 kHz F32
//! stereo. The mixer adds the tracks at their gains, limits the sum, and
//! feeds `AudioEncoder`. The demuxer delivers the tracks in time order, so
//! each track queue stays short.

use ff::format::Sample;
use ff::format::sample::Type as SampleType;
use ff::software::resampling;
use ff::{ChannelLayout, Rational, Rescale, codec, decoder, frame};
use ffmpeg_next as ff;

use crate::audio::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, AudioEncoder};
use crate::frame::EncodedPacket;
use crate::{EncodeError, StreamParams};

const NS: Rational = Rational(1, 1_000_000_000);
/// Samples of one encoder block.
const BLOCK: usize = AUDIO_FRAME * AUDIO_CHANNELS;
/// Level where the limiter starts to bend the sum.
const KNEE: f32 = 0.8;

/// Add the tracks without a fixed divisor, so a quiet or silent track never
/// lowers the others. A soft limiter bends only the peaks above `KNEE`
/// towards 1.0, so a loud sum does not clip hard.
fn limit(x: f32) -> f32 {
    let a = x.abs();
    if a <= KNEE {
        x
    } else {
        let room = 1.0 - KNEE;
        x.signum() * (KNEE + room * ((a - KNEE) / room).tanh())
    }
}

struct Track {
    stream: usize,
    dec: decoder::Audio,
    rs: Option<resampling::Context>,
    gain: f32,
    in_tb: Rational,
    /// Interleaved stereo samples that wait for the mix.
    queue: Vec<f32>,
    /// Time of the first sample in ns from the output start.
    first_ns: Option<i64>,
    done: bool,
}

/// Mixes input audio streams into one Opus stream.
pub(crate) struct Mixer {
    tracks: Vec<Track>,
    enc: AudioEncoder,
    /// Time of the next block in ns. `None` until the first block.
    next_ns: Option<i64>,
}

impl Mixer {
    /// `title` is the track name in the output.
    pub(crate) fn open(bitrate: u32, title: &str) -> Result<Self, EncodeError> {
        Ok(Self {
            tracks: Vec::new(),
            // The caller writes each packet to its own output stream.
            enc: AudioEncoder::open(bitrate, 0, title)?,
            next_ns: None,
        })
    }

    pub(crate) fn stream_params(&self) -> &StreamParams {
        self.enc.stream_params()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    /// Add input stream `stream` with linear `gain`.
    pub(crate) fn add(
        &mut self,
        stream: usize,
        params: codec::Parameters,
        in_tb: Rational,
        gain: f32,
    ) -> Result<(), EncodeError> {
        let dec = codec::context::Context::from_parameters(params)?
            .decoder()
            .audio()?;
        self.tracks.push(Track {
            stream,
            dec,
            rs: None,
            gain,
            in_tb,
            queue: Vec::new(),
            first_ns: None,
            done: false,
        });
        Ok(())
    }

    /// Feed one packet of input stream `stream`. `start_ns` is the input
    /// time of the output start. Returns the packets that are ready.
    pub(crate) fn send(
        &mut self,
        stream: usize,
        pkt: &ff::Packet,
        start_ns: i64,
    ) -> Result<Vec<EncodedPacket>, EncodeError> {
        let Some(t) = self.tracks.iter_mut().find(|t| t.stream == stream) else {
            return Ok(Vec::new());
        };
        t.dec.send_packet(pkt)?;
        t.drain(start_ns)?;
        self.mix()
    }

    /// Flush the tracks and the encoder at the end of the input.
    pub(crate) fn finish(&mut self, start_ns: i64) -> Result<Vec<EncodedPacket>, EncodeError> {
        for t in &mut self.tracks {
            t.dec.send_eof()?;
            t.drain(start_ns)?;
            while let Some(rs) = t.rs.as_mut() {
                let mut conv = out_frame(4096);
                rs.flush(&mut conv)?;
                if conv.samples() == 0 {
                    break;
                }
                t.take(&conv);
            }
            t.done = true;
        }
        let mut out = self.mix()?;
        out.extend(self.enc.finish()?);
        Ok(out)
    }

    /// Encode every block that all open tracks can fill. A track that has
    /// no samples yet holds the mix back, so the tracks stay in sync.
    fn mix(&mut self) -> Result<Vec<EncodedPacket>, EncodeError> {
        let mut out = Vec::new();
        let step = 1_000_000_000 * AUDIO_FRAME as i64 / i64::from(AUDIO_RATE);
        loop {
            let ready = self.tracks.iter().all(|t| t.done || t.queue.len() >= BLOCK);
            let any = self.tracks.iter().any(|t| !t.queue.is_empty());
            if !ready || !any {
                return Ok(out);
            }
            let start = match self.next_ns {
                Some(s) => s,
                None => {
                    // Tracks that start later get leading silence.
                    let s = self.tracks.iter().filter_map(|t| t.first_ns).min();
                    let s = s.unwrap_or(0);
                    for t in &mut self.tracks {
                        if let Some(f) = t.first_ns {
                            let n = ((f - s) * i64::from(AUDIO_RATE) / 1_000_000_000) as usize;
                            t.queue
                                .splice(0..0, std::iter::repeat_n(0.0, n * AUDIO_CHANNELS));
                        }
                    }
                    s
                }
            };
            let mut mixed = vec![0.0f32; BLOCK];
            for t in &mut self.tracks {
                let n = t.queue.len().min(BLOCK);
                for (m, s) in mixed.iter_mut().zip(&t.queue[..n]) {
                    *m += s * t.gain;
                }
                t.queue.drain(..n);
            }
            for m in &mut mixed {
                *m = limit(*m);
            }
            out.extend(self.enc.encode(start, &mixed)?);
            self.next_ns = Some(start + step);
        }
    }
}

impl Track {
    fn drain(&mut self, start_ns: i64) -> Result<(), EncodeError> {
        let mut f = frame::Audio::empty();
        loop {
            match self.dec.receive_frame(&mut f) {
                Ok(()) => self.push(&mut f, start_ns)?,
                Err(e) if again(&e) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn push(&mut self, f: &mut frame::Audio, start_ns: i64) -> Result<(), EncodeError> {
        if self.first_ns.is_none() {
            let ts = f
                .timestamp()
                .or(f.pts())
                .unwrap_or(0)
                .rescale(self.in_tb, NS);
            // The track starts at the output start, like the video.
            self.first_ns = Some((ts - start_ns).max(0));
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
        Ok(())
    }

    fn take(&mut self, conv: &frame::Audio) {
        if conv.samples() > 0 {
            let s = conv.plane::<f32>(0);
            self.queue
                .extend_from_slice(&s[..conv.samples() * AUDIO_CHANNELS]);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_keeps_quiet_samples_and_bounds_loud_ones() {
        assert_eq!(limit(0.5), 0.5);
        assert_eq!(limit(-0.8), -0.8);
        assert!((0.99..=1.0).contains(&limit(3.0)));
        assert!((-1.0..=-0.99).contains(&limit(-3.0)));
        assert!(limit(1.0) > limit(0.9));
    }
}
