//! Mix of the audio tracks of a clip into one stereo Opus track.
//!
//! Each track goes through its decoder and a resampler to 48 kHz F32
//! stereo. Each decoded frame goes to its place on the output timeline
//! (`Line::place`): a gap in the timestamps becomes silence, and samples
//! for a time that is already filled are dropped. The mixer adds the
//! tracks at their gains, limits the sum, and feeds `AudioEncoder`.
//!
//! The demuxer delivers the tracks in time order, with a delay of up to
//! `LAG` between the tracks. A track with no data for a time more than
//! `LAG` behind the newest packet of the mix is silent there. A track that
//! ends early thus does not hold the other tracks back until `finish`.

use std::collections::VecDeque;

use ff::format::Sample;
use ff::format::sample::Type as SampleType;
use ff::software::resampling;
use ff::{ChannelLayout, Rational, Rescale, codec, decoder, frame};
use ffmpeg_next as ff;

use crate::audio::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, AudioEncoder};
use crate::frame::EncodedPacket;
use crate::{EncodeError, StreamParams};

const NS: Rational = Rational(1, 1_000_000_000);
/// Time base of the output timeline: one output frame (stereo sample).
const FRAME_TB: Rational = Rational(1, AUDIO_RATE);
/// Samples of one encoder block.
const BLOCK: usize = AUDIO_FRAME * AUDIO_CHANNELS;
/// Level where the limiter starts to bend the sum.
const KNEE: f32 = 0.8;
/// A frame that starts at most this many frames (2 ms) away from the end
/// of its track continues the track. Rounded container timestamps and the
/// resampler delay cause such small offsets.
const JITTER: i64 = AUDIO_RATE as i64 / 500;
/// Most delay in frames (1 s) of one track behind another track in demux
/// order. The MP4 demuxer reads by file position within 1 s.
const LAG: i64 = AUDIO_RATE as i64;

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

/// A contiguous run of interleaved stereo samples on a `Line`.
struct Segment {
    start: i64,
    samples: Vec<f32>,
    /// Number of frames already consumed from the front of `samples`.
    pos: usize,
}

impl Segment {
    fn remaining(&self) -> usize {
        self.samples.len() / AUDIO_CHANNELS - self.pos
    }

    fn slice(&self, frames: usize) -> &[f32] {
        let start = self.pos * AUDIO_CHANNELS;
        &self.samples[start..start + frames * AUDIO_CHANNELS]
    }

    fn advance(&mut self, frames: usize) {
        self.pos += frames;
        self.start = self.start.saturating_add(frames as i64);
    }
}

/// The samples of one track on the output timeline. Frame 0 is the output
/// start.
struct Line {
    gain: f32,
    /// Queued sample runs in timeline order. Gaps between runs are silent.
    segments: VecDeque<Segment>,
    /// The frame after the last queued frame. `None` until the first data.
    end: Option<i64>,
    /// No more data comes.
    done: bool,
}

impl Line {
    fn new(gain: f32) -> Self {
        Self {
            gain,
            segments: VecDeque::new(),
            end: None,
            done: false,
        }
    }

    /// The first queued frame.
    fn front(&self) -> Option<i64> {
        self.segments.front().map(|s| s.start).or(self.end)
    }

    /// Put interleaved samples `s` that start at frame `at` on the line.
    /// A gap after the end stays silent until read. Samples before the end,
    /// or before frame 0, are dropped.
    fn place(&mut self, at: i64, s: &[f32]) {
        let mut at = at;
        if let Some(end) = self.end
            && at.abs_diff(end) <= JITTER as u64
        {
            at = end;
        }
        let floor = self.end.unwrap_or(0);
        let frames = (s.len() / AUDIO_CHANNELS) as i64;
        let cut = floor.saturating_sub(at).clamp(0, frames);
        if cut == frames {
            return;
        }
        let start = at.saturating_add(cut);
        let tail = &s[cut as usize * AUDIO_CHANNELS..frames as usize * AUDIO_CHANNELS];
        self.segments.push_back(Segment {
            start,
            samples: tail.to_vec(),
            pos: 0,
        });
        self.end = Some(at.saturating_add(frames));
    }

    /// Put samples right after the end (or at frame 0).
    fn append(&mut self, s: &[f32]) {
        self.place(self.end.unwrap_or(0), s);
    }

    /// Add the frames `[n, n + AUDIO_FRAME)` at the gain to `out`, then
    /// remove them. Frames without data are silence. The line counts as
    /// filled up to the block end, so later data for that time is dropped.
    fn take(&mut self, n: i64, out: &mut [f32]) {
        let stop = n.saturating_add(AUDIO_FRAME as i64);
        while let Some(seg) = self.segments.front_mut() {
            if seg.start < n {
                let drop = n.saturating_sub(seg.start).min(seg.remaining() as i64) as usize;
                seg.advance(drop);
                if seg.remaining() == 0 {
                    self.segments.pop_front();
                    continue;
                }
            }
            if seg.start >= stop {
                break;
            }
            let skip = (seg.start - n) as usize * AUDIO_CHANNELS;
            let take = ((stop - seg.start) as usize).min(seg.remaining());
            for (m, s) in out[skip..].iter_mut().zip(seg.slice(take)) {
                *m += s * self.gain;
            }
            seg.advance(take);
            if seg.remaining() == 0 {
                self.segments.pop_front();
            } else {
                break;
            }
        }
        self.end = Some(self.end.map_or(stop, |e| e.max(stop)));
    }

    #[cfg(test)]
    fn queued_samples(&self) -> usize {
        self.segments
            .iter()
            .map(|s| s.remaining() * AUDIO_CHANNELS)
            .sum()
    }
}

/// The lines of all tracks and the mix position.
struct Timeline {
    lines: Vec<Line>,
    /// The first frame of the next block. `None` until the first block.
    next: Option<i64>,
    /// Lines without data before this frame are silent there.
    horizon: i64,
}

impl Timeline {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            next: None,
            horizon: i64::MIN,
        }
    }

    /// A packet of a mixed track starts at frame `at`. No track brings
    /// data for a time more than `LAG` before it.
    fn seen(&mut self, at: i64) {
        self.horizon = self.horizon.max(at.saturating_sub(LAG));
    }

    /// The next mixed block and its first frame, when every line has data
    /// for it or cannot get data for it any more.
    fn pop(&mut self) -> Option<(i64, Vec<f32>)> {
        let n = match self.next {
            Some(n) => n,
            None => {
                // The earliest data starts the output. Tracks that start
                // later get leading silence.
                let start = self.lines.iter().filter_map(Line::front).min()?;
                let sure = |l: &Line| l.done || l.end.is_some() || self.horizon >= start;
                if !self.lines.iter().all(sure) {
                    return None;
                }
                start
            }
        };
        let stop = n + AUDIO_FRAME as i64;
        let ready = |l: &Line| l.done || l.end.is_some_and(|e| e >= stop) || self.horizon >= stop;
        if !self.lines.iter().all(ready) {
            return None;
        }
        // At the end of the input, stop after the last data.
        if self
            .lines
            .iter()
            .all(|l| l.done && l.end.is_none_or(|e| e <= n))
        {
            return None;
        }
        let mut mixed = vec![0.0f32; BLOCK];
        for l in &mut self.lines {
            l.take(n, &mut mixed);
        }
        for m in &mut mixed {
            *m = limit(*m);
        }
        self.next = Some(stop);
        Some((n, mixed))
    }
}

struct Track {
    stream: usize,
    dec: decoder::Audio,
    rs: Option<resampling::Context>,
    in_tb: Rational,
}

/// Mixes input audio streams into one Opus stream.
pub(crate) struct Mixer {
    /// `tracks[i]` fills `timeline.lines[i]`.
    tracks: Vec<Track>,
    timeline: Timeline,
    enc: AudioEncoder,
}

impl Mixer {
    /// `title` is the track name in the output.
    pub(crate) fn open(bitrate: u32, title: &str) -> Result<Self, EncodeError> {
        Ok(Self {
            tracks: Vec::new(),
            timeline: Timeline::new(),
            // The caller writes each packet to its own output stream.
            enc: AudioEncoder::open(bitrate, 0, title)?,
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
        let mut dec = codec::context::Context::from_parameters(params)?.decoder();
        // Without the packet time base, the decoder does not move the
        // frame times past the skipped samples (Opus pre-skip).
        dec.set_packet_time_base(in_tb);
        self.tracks.push(Track {
            stream,
            dec: dec.audio()?,
            rs: None,
            in_tb,
        });
        self.timeline.lines.push(Line::new(gain));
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
        let Some(i) = self.tracks.iter().position(|t| t.stream == stream) else {
            return Ok(Vec::new());
        };
        let t = &mut self.tracks[i];
        if let Some(p) = pkt.pts().or(pkt.dts()) {
            self.timeline.seen(t.at(p, start_ns));
        }
        t.dec.send_packet(pkt)?;
        t.drain(&mut self.timeline.lines[i], start_ns)?;
        self.mix()
    }

    /// Flush the tracks and the encoder at the end of the input.
    pub(crate) fn finish(&mut self, start_ns: i64) -> Result<Vec<EncodedPacket>, EncodeError> {
        for (t, line) in self.tracks.iter_mut().zip(&mut self.timeline.lines) {
            t.dec.send_eof()?;
            t.drain(line, start_ns)?;
            while let Some(rs) = t.rs.as_mut() {
                let mut conv = out_frame(4096);
                rs.flush(&mut conv)?;
                if conv.samples() == 0 {
                    break;
                }
                line.append(samples(&conv));
            }
            line.done = true;
        }
        let mut out = self.mix()?;
        out.extend(self.enc.finish()?);
        Ok(out)
    }

    /// Encode every block that is ready.
    fn mix(&mut self) -> Result<Vec<EncodedPacket>, EncodeError> {
        let mut out = Vec::new();
        while let Some((n, block)) = self.timeline.pop() {
            out.extend(self.enc.encode(n.rescale(FRAME_TB, NS), &block)?);
        }
        Ok(out)
    }
}

impl Track {
    /// The output frame of input time `ts`.
    fn at(&self, ts: i64, start_ns: i64) -> i64 {
        ts.rescale(self.in_tb, FRAME_TB) - start_ns.rescale(NS, FRAME_TB)
    }

    fn drain(&mut self, line: &mut Line, start_ns: i64) -> Result<(), EncodeError> {
        let mut f = frame::Audio::empty();
        loop {
            match self.dec.receive_frame(&mut f) {
                Ok(()) => self.push(&mut f, line, start_ns)?,
                Err(e) if again(&e) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn push(
        &mut self,
        f: &mut frame::Audio,
        line: &mut Line,
        start_ns: i64,
    ) -> Result<(), EncodeError> {
        let at = f.timestamp().or(f.pts()).map(|ts| self.at(ts, start_ns));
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
        let rs = self.rs.as_mut().expect("resampler is initialized");
        let delay = rs.delay().map_or(0, |d| d.output);
        let mut conv = out_frame(resample_out_cap(f.samples(), f.rate(), delay));
        rs.run(f, &mut conv)?;
        match at {
            Some(at) => line.place(at, samples(&conv)),
            None => line.append(samples(&conv)),
        }
        Ok(())
    }
}

/// Output frame capacity for resampling `in_samples` at `in_rate` with
/// `delay_out` buffered output samples in the resampler.
fn resample_out_cap(in_samples: usize, in_rate: u32, delay_out: i64) -> usize {
    let rate = u64::from(in_rate.max(1));
    let delay = u64::try_from(delay_out).unwrap_or(0);
    let need = (in_samples as u64)
        .saturating_mul(AUDIO_RATE as u64)
        .div_ceil(rate)
        .saturating_add(delay)
        .saturating_add(64);
    usize::try_from(need).unwrap_or(usize::MAX)
}

/// The interleaved samples of a resampler output frame.
fn samples(conv: &frame::Audio) -> &[f32] {
    if conv.samples() == 0 {
        return &[];
    }
    &conv.plane::<f32>(0)[..conv.samples() * AUDIO_CHANNELS]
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

    const F: i64 = AUDIO_FRAME as i64;

    /// `frames` stereo frames of the level `v`.
    fn tone(frames: i64, v: f32) -> Vec<f32> {
        vec![v; frames as usize * AUDIO_CHANNELS]
    }

    /// Every ready block of the timeline, as (first frame, left samples).
    fn drain(t: &mut Timeline) -> Vec<(i64, Vec<f32>)> {
        let mut out = Vec::new();
        while let Some((n, b)) = t.pop() {
            out.push((n, b.iter().step_by(AUDIO_CHANNELS).copied().collect()));
        }
        out
    }

    /// The level at output frame `at`.
    fn level(blocks: &[(i64, Vec<f32>)], at: i64) -> f32 {
        let (n, b) = blocks
            .iter()
            .find(|(n, _)| (*n..*n + F).contains(&at))
            .unwrap();
        b[(at - n) as usize]
    }

    fn timeline(gains: &[f32]) -> Timeline {
        let mut t = Timeline::new();
        t.lines = gains.iter().map(|g| Line::new(*g)).collect();
        t
    }

    #[test]
    fn a_gap_in_the_timestamps_becomes_silence() {
        let mut t = timeline(&[1.0]);
        t.lines[0].place(0, &tone(4 * F, 0.5));
        // 3 blocks of gap, then more data.
        t.lines[0].place(7 * F, &tone(3 * F, 0.25));
        t.lines[0].done = true;
        let b = drain(&mut t);
        assert_eq!(b.len(), 10);
        assert_eq!(level(&b, 3 * F), 0.5);
        assert_eq!(level(&b, 4 * F), 0.0);
        assert_eq!(level(&b, 7 * F - 1), 0.0);
        assert_eq!(level(&b, 7 * F), 0.25);
    }

    #[test]
    fn small_timestamp_jitter_does_not_make_a_gap() {
        let mut t = timeline(&[1.0]);
        t.lines[0].place(0, &tone(2 * F, 0.5));
        t.lines[0].place(2 * F + JITTER, &tone(2 * F, 0.5));
        t.lines[0].place(4 * F - JITTER, &tone(2 * F, 0.5));
        t.lines[0].done = true;
        let b = drain(&mut t);
        assert_eq!(b.len(), 6);
        assert!(b.iter().flat_map(|(_, s)| s).all(|v| *v == 0.5));
    }

    #[test]
    fn samples_for_a_time_that_is_filled_are_dropped() {
        let mut t = timeline(&[1.0]);
        t.lines[0].place(0, &tone(4 * F, 0.5));
        // Starts 2 blocks back: only the last 2 blocks are new.
        t.lines[0].place(2 * F, &tone(4 * F, 0.25));
        // Entirely in the past.
        t.lines[0].place(0, &tone(F, 0.9));
        t.lines[0].done = true;
        let b = drain(&mut t);
        assert_eq!(b.len(), 6);
        assert_eq!(level(&b, 0), 0.5);
        assert_eq!(level(&b, 4 * F - 1), 0.5);
        assert_eq!(level(&b, 4 * F), 0.25);
    }

    #[test]
    fn a_late_track_gets_leading_silence() {
        let mut t = timeline(&[1.0, 1.0]);
        t.lines[0].place(0, &tone(4 * F, 0.25));
        t.lines[1].place(2 * F, &tone(2 * F, 0.5));
        t.lines.iter_mut().for_each(|l| l.done = true);
        let b = drain(&mut t);
        assert_eq!(b.len(), 4);
        assert_eq!(level(&b, F), 0.25);
        assert_eq!(level(&b, 2 * F), 0.75);
    }

    #[test]
    fn a_track_that_ended_early_does_not_hold_the_mix() {
        let mut t = timeline(&[1.0, 1.0]);
        t.lines[1].place(0, &tone(2 * F, 0.5));
        let seconds = 10;
        let mut popped = 0;
        for k in 0..seconds * AUDIO_RATE as i64 / F {
            t.lines[0].place(k * F, &tone(F, 0.25));
            t.seen(k * F);
            popped += drain(&mut t).len() as i64;
            // The queue of the track that goes on stays near `LAG`.
            assert!(t.lines[0].queued_samples() as i64 <= (LAG + 2 * F) * AUDIO_CHANNELS as i64);
        }
        // All blocks but the last `LAG` of time are out before the end.
        let total = seconds * AUDIO_RATE as i64 / F;
        assert!(popped >= total - LAG / F - 2, "{popped} of {total}");
        t.lines.iter_mut().for_each(|l| l.done = true);
        popped += drain(&mut t).len() as i64;
        assert_eq!(popped, total);
    }

    #[test]
    fn a_track_with_no_data_is_silent_after_the_lag() {
        let mut t = timeline(&[1.0, 1.0]);
        t.lines[0].place(0, &tone(F, 0.25));
        assert!(t.pop().is_none());
        // Packets of the other tracks reach `LAG` past the first block.
        t.seen(F + LAG);
        let b = drain(&mut t);
        assert_eq!(b.len(), 1);
        assert_eq!(level(&b, 0), 0.25);
    }

    #[test]
    fn take_removes_one_block() {
        let mut l = Line::new(1.0);
        l.place(0, &tone(10 * F, 1.0));
        let mut out = vec![0.0; BLOCK];
        l.take(0, &mut out);
        assert_eq!(l.queued_samples(), 9 * BLOCK);
        assert_eq!(l.front(), Some(F));
    }

    #[test]
    fn line_handles_large_gaps_and_extreme_timestamps() {
        let mut l = Line::new(1.0);
        l.place(0, &tone(F, 0.5));
        // Ten-hour gap stays lazy with no silence allocation.
        let ten_hours = 10 * 3600 * AUDIO_RATE as i64;
        l.place(ten_hours, &tone(F, 0.25));
        assert_eq!(l.queued_samples(), 2 * BLOCK);

        let mut out = vec![0.0; BLOCK];
        l.take(0, &mut out);
        assert_eq!(out[0], 0.5);

        out.fill(0.0);
        l.take(F, &mut out);
        assert_eq!(out[0], 0.0);

        out.fill(0.0);
        l.take(ten_hours, &mut out);
        assert_eq!(out[0], 0.25);

        // Extreme timestamps do not overflow.
        let mut extreme = Line::new(1.0);
        extreme.place(i64::MIN, &tone(F, 0.5));
        extreme.place(i64::MAX, &tone(F, 0.5));
    }

    #[test]
    fn resample_out_cap_covers_low_sample_rates() {
        // 8 kHz -> 48 kHz is 6x; 1024 input samples need at least 6144 output samples.
        assert!(resample_out_cap(1024, 8_000, 0) >= 6144 + 64);
        assert!(resample_out_cap(1024, 16_000, 500) >= 3072 + 500 + 64);

        // Run a real 8 kHz -> 48 kHz resample pass and check no FIFO buildup.
        crate::init().unwrap();
        let mut rs = resampling::Context::get(
            Sample::F32(SampleType::Packed),
            ChannelLayout::STEREO,
            8_000,
            Sample::F32(SampleType::Packed),
            ChannelLayout::STEREO,
            AUDIO_RATE as u32,
        )
        .unwrap();
        let mut src =
            frame::Audio::new(Sample::F32(SampleType::Packed), 1024, ChannelLayout::STEREO);
        src.set_rate(8_000);
        src.plane_mut::<f32>(0).fill(0.25);
        for _ in 0..5 {
            let delay = rs.delay().map_or(0, |d| d.output);
            let mut conv = out_frame(resample_out_cap(src.samples(), src.rate(), delay));
            rs.run(&src, &mut conv).unwrap();
            assert!(
                conv.samples() >= 6000,
                "got only {} samples",
                conv.samples()
            );
        }
    }
}
