//! Video encoder on FFmpeg `libavcodec`.

use std::sync::Arc;

use ff::format::Pixel;
use ff::software::scaling;
use ff::{Dictionary, Rational, codec, encoder, frame};
use ffmpeg_next as ff;

use crate::backend::{Backend, Candidate, EncoderOptions};
use crate::frame::{EncodedPacket, PixelFormat, TIME_BASE_DEN, VideoFrame};
use crate::{EncodeError, StreamParams, init};

/// The swscale context holds a raw pointer, so FFmpeg-next does not mark it `Send`.
struct Scaler {
    src: Pixel,
    ctx: scaling::Context,
}

// SAFETY: a `SwsContext` has no thread affinity. `Encoder` owns the scaler
// and uses it from one thread at a time (`&mut self`).
unsafe impl Send for Scaler {}

/// An open video encoder.
pub struct Encoder {
    enc: encoder::Video,
    candidate: Candidate,
    options: EncoderOptions,
    width: u32,
    height: u32,
    input: Pixel,
    frame_duration: i64,
    scaler: Option<Scaler>,
    params: StreamParams,
}

/// Pixel format the encoder receives.
fn encoder_input(backend: Backend) -> Pixel {
    match backend {
        // libx265 has no NV12 input. YUV420P works for both software encoders.
        Backend::Software => Pixel::YUV420P,
        // VA-API needs a hardware frames context with `Pixel::VAAPI` frames.
        // That comes with the DMA-BUF path. Until then a VA-API open fails
        // and `Encoder::open` moves to the next candidate.
        Backend::Nvenc | Backend::Vaapi => Pixel::NV12,
    }
}

fn to_pixel(f: PixelFormat) -> Pixel {
    match f {
        PixelFormat::Nv12 => Pixel::NV12,
        PixelFormat::Bgra => Pixel::BGRA,
    }
}

fn open_one(
    c: &Candidate,
    options: &EncoderOptions,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<encoder::Video, ff::Error> {
    let codec = encoder::find_by_name(c.encoder).ok_or(ff::Error::EncoderNotFound)?;
    let mut enc = codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()?;
    enc.set_width(width);
    enc.set_height(height);
    enc.set_format(encoder_input(c.backend));
    enc.set_time_base(Rational(1, TIME_BASE_DEN));
    enc.set_frame_rate(Some(Rational(fps as i32, 1)));
    // SPS/PPS go to extradata. Matroska and MP4 need them there.
    // Closed GOPs: no frame refers back past a keyframe, so a clip that
    // starts at any keyframe decodes from its first frame.
    enc.set_flags(codec::Flags::GLOBAL_HEADER | codec::Flags::CLOSED_GOP);
    let mut dict = Dictionary::new();
    for (k, v) in &open_options(c.encoder, options) {
        dict.set(k, v);
    }
    enc.open_with(dict)
}

/// The options to open `encoder` with.
///
/// libx265 ignores `AV_CODEC_FLAG_CLOSED_GOP`. For libx265, this function
/// adds `open-gop=0` to `x265-params`, and keeps the other x265 parameters.
fn open_options(encoder: &str, options: &EncoderOptions) -> Vec<(&'static str, String)> {
    let mut out = options.clone();
    if encoder == "libx265" {
        match out.iter_mut().find(|(k, _)| *k == "x265-params") {
            Some((_, v)) if !v.is_empty() => v.push_str(":open-gop=0"),
            Some((_, v)) => v.push_str("open-gop=0"),
            None => out.push(("x265-params", "open-gop=0".into())),
        }
    }
    out
}

impl Encoder {
    /// Open the first candidate that works.
    ///
    /// For each candidate, the option sets are tried in order. VA-API thus
    /// retries with its minimal set when the full set fails.
    pub fn open(
        candidates: &[Candidate],
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self, EncodeError> {
        init()?;
        if width == 0 || height == 0 || fps == 0 {
            return Err(EncodeError::BadFrame("zero width, height or fps".into()));
        }
        let mut attempts = Vec::new();
        for c in candidates {
            for options in &c.option_sets {
                match open_one(c, options, width, height, fps) {
                    Ok(enc) => {
                        let params = StreamParams {
                            parameters: codec::Parameters::from(&enc),
                            time_base: Rational(1, TIME_BASE_DEN),
                            title: None,
                        };
                        return Ok(Self {
                            enc,
                            candidate: c.clone(),
                            options: options.clone(),
                            width,
                            height,
                            input: encoder_input(c.backend),
                            frame_duration: i64::from(TIME_BASE_DEN) / i64::from(fps),
                            scaler: None,
                            params,
                        });
                    }
                    Err(e) => attempts.push(format!("{} {:?}: {e}", c.encoder, options)),
                }
            }
        }
        Err(EncodeError::NoEncoder(attempts))
    }

    /// The candidate that opened.
    pub fn candidate(&self) -> &Candidate {
        &self.candidate
    }

    /// The option set that opened.
    pub fn options(&self) -> &EncoderOptions {
        &self.options
    }

    /// Stream parameters for the muxer.
    pub fn stream_params(&self) -> &StreamParams {
        &self.params
    }

    /// Encode one frame. Returns the packets the encoder has ready.
    pub fn encode(&mut self, f: &VideoFrame<'_>) -> Result<Vec<EncodedPacket>, EncodeError> {
        if f.width != self.width || f.height != self.height {
            return Err(EncodeError::BadFrame(format!(
                "frame {}x{} does not match encoder {}x{}",
                f.width, f.height, self.width, self.height
            )));
        }
        let src = fill_frame(f)?;
        let mut out = if src.format() == self.input {
            src
        } else {
            let scaler = match &mut self.scaler {
                Some(s) if s.src == src.format() => s,
                slot => slot.insert(Scaler {
                    src: src.format(),
                    ctx: scaling::Context::get(
                        src.format(),
                        self.width,
                        self.height,
                        self.input,
                        self.width,
                        self.height,
                        scaling::Flags::BILINEAR,
                    )?,
                }),
            };
            let mut dst = frame::Video::empty();
            scaler.ctx.run(&src, &mut dst)?;
            dst
        };
        out.set_pts(Some(f.pts_ns / 1000));
        self.enc.send_frame(&out)?;
        self.drain()
    }

    /// Flush the encoder at end of stream.
    pub fn finish(&mut self) -> Result<Vec<EncodedPacket>, EncodeError> {
        self.enc.send_eof()?;
        self.drain()
    }

    fn drain(&mut self) -> Result<Vec<EncodedPacket>, EncodeError> {
        let mut out = Vec::new();
        let mut pkt = ff::Packet::empty();
        loop {
            match self.enc.receive_packet(&mut pkt) {
                Ok(()) => {
                    let pts = pkt.pts().unwrap_or(0);
                    let duration = match pkt.duration() {
                        0 => self.frame_duration,
                        d => d,
                    };
                    out.push(EncodedPacket {
                        stream_index: 0,
                        data: Arc::from(pkt.data().unwrap_or_default()),
                        pts,
                        dts: pkt.dts().unwrap_or(pts),
                        duration,
                        keyframe: pkt.is_key(),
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

/// Copy a CPU frame into an FFmpeg frame. Checks plane count and sizes.
fn fill_frame(f: &VideoFrame<'_>) -> Result<frame::Video, EncodeError> {
    let (w, h) = (f.width as usize, f.height as usize);
    // (row bytes, rows) for each plane.
    let layout: Vec<(usize, usize)> = match f.format {
        PixelFormat::Nv12 => vec![(w, h), (w.div_ceil(2) * 2, h.div_ceil(2))],
        PixelFormat::Bgra => vec![(w * 4, h)],
    };
    if f.planes.len() != layout.len() {
        return Err(EncodeError::BadFrame(format!(
            "{:?} needs {} planes, got {}",
            f.format,
            layout.len(),
            f.planes.len()
        )));
    }
    let mut out = frame::Video::new(to_pixel(f.format), f.width, f.height);
    for (i, (plane, &(row, rows))) in f.planes.iter().zip(&layout).enumerate() {
        if plane.stride < row || plane.data.len() < plane.stride * (rows - 1) + row {
            return Err(EncodeError::BadFrame(format!("plane {i} is too small")));
        }
        let dst_stride = out.stride(i);
        let dst = out.data_mut(i);
        for y in 0..rows {
            let s = &plane.data[y * plane.stride..y * plane.stride + row];
            dst[y * dst_stride..y * dst_stride + row].copy_from_slice(s);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libx265_gets_closed_gop_param() {
        let o: EncoderOptions = vec![("preset", "ultrafast".into())];
        let got = open_options("libx265", &o);
        assert!(got.contains(&("x265-params", "open-gop=0".into())));
        assert!(got.contains(&("preset", "ultrafast".into())));

        let o: EncoderOptions = vec![("x265-params", "log-level=error".into())];
        assert_eq!(
            open_options("libx265", &o),
            vec![("x265-params", "log-level=error:open-gop=0".to_string())]
        );
    }

    #[test]
    fn other_encoders_unchanged() {
        let o: EncoderOptions = vec![("preset", "ultrafast".into())];
        assert_eq!(open_options("libx264", &o), o);
        assert_eq!(open_options("hevc_nvenc", &o), o);
    }
}
