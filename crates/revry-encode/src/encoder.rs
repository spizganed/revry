//! Video encoder on FFmpeg `libavcodec`.

use std::sync::Arc;

use ff::format::Pixel;
use ff::software::scaling;
use ff::{Dictionary, Rational, codec, encoder, frame};
use ffmpeg_next as ff;

use crate::backend::{Backend, Candidate, Codec, EncoderOptions};
use crate::frame::{EncodedPacket, PixelFormat, TIME_BASE_DEN, VideoFrame};
use crate::gpu::{self, BufRef, GpuFrame};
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
    /// Input frame dimensions accepted by `encode` (may be larger than output).
    src_width: u32,
    src_height: u32,
    /// Encoded output dimensions.
    width: u32,
    height: u32,
    input: Pixel,
    frame_duration: i64,
    scaler: Option<Scaler>,
    params: StreamParams,
    /// AV1 without a sequence header in the extradata. The first packet
    /// sets the crop, so `stream_params` is final after the first packet.
    crop_pending: bool,
    /// `params` changed after `stream_params` was last taken.
    params_changed: bool,
    /// VA-API frames context: CPU frames go up to the GPU before encode.
    upload: Option<BufRef>,
    /// The encoder takes GPU frames (`encode_gpu`), not CPU frames.
    gpu: bool,
}

/// Pixel format of the CPU frames for the encoder. VA-API gets them
/// uploaded into NV12 surfaces.
fn encoder_input(backend: Backend) -> Pixel {
    match backend {
        // libx265 has no NV12 input. YUV420P works for both software encoders.
        Backend::Software => Pixel::YUV420P,
        Backend::Nvenc | Backend::Vaapi => Pixel::NV12,
    }
}

fn to_pixel(f: PixelFormat) -> Pixel {
    match f {
        PixelFormat::Nv12 => Pixel::NV12,
        PixelFormat::Bgra => Pixel::BGRA,
    }
}

/// Opens one encoder. With `hw`, the encoder takes hardware frames of
/// that frames context and pixel format.
fn open_one(
    c: &Candidate,
    options: &EncoderOptions,
    width: u32,
    height: u32,
    fps: u32,
    hw: Option<(&BufRef, Pixel)>,
) -> Result<encoder::Video, ff::Error> {
    let codec = encoder::find_by_name(c.encoder).ok_or(ff::Error::EncoderNotFound)?;
    let mut enc = codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()?;
    enc.set_width(width);
    enc.set_height(height);
    match hw {
        Some((frames, pixel)) => {
            enc.set_format(pixel);
            let r = frames
                .new_ref()
                .map_err(|_| ff::Error::from(ff::ffi::AVERROR(ff::ffi::ENOMEM)))?;
            // SAFETY: the context is valid and not open. It takes
            // ownership of the new reference and frees it on close.
            unsafe { (*enc.as_mut_ptr()).hw_frames_ctx = r.into_raw() };
        }
        None => enc.set_format(encoder_input(c.backend)),
    }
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

/// Read the extradata of codec parameters. Empty when there is none.
fn extradata(par: &codec::Parameters) -> &[u8] {
    // SAFETY: `as_ptr` gives the valid `AVCodecParameters` of `par`. When
    // `extradata` is not null, it points to `extradata_size` valid bytes
    // that live as long as `par`.
    unsafe {
        let p = par.as_ptr();
        if (*p).extradata.is_null() || (*p).extradata_size <= 0 {
            &[]
        } else {
            std::slice::from_raw_parts((*p).extradata, (*p).extradata_size as usize)
        }
    }
}

/// Padding `(right, bottom)` of an AV1 stream: the coded size from the
/// sequence header in `data` minus the requested size. The AV1 bitstream
/// has no crop field, so the muxer must write the crop. `None` when `data`
/// has no sequence header. A coded size below the request gives no padding.
fn av1_padding(data: &[u8], width: u32, height: u32) -> Option<(u32, u32)> {
    let (cw, ch) = crate::av1::coded_size(data)?;
    Some((cw.saturating_sub(width), ch.saturating_sub(height)))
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
        Self::open_scaled(candidates, width, height, width, height, fps)
    }

    /// Open the first candidate that works, scaling CPU frames from
    /// `src_width x src_height` to `out_width x out_height`.
    pub fn open_scaled(
        candidates: &[Candidate],
        src_width: u32,
        src_height: u32,
        out_width: u32,
        out_height: u32,
        fps: u32,
    ) -> Result<Self, EncodeError> {
        Self::open_inner(
            candidates, src_width, src_height, out_width, out_height, fps, None,
        )
    }

    /// Opens the first candidate of the backend of `first` that works. The
    /// encoder takes GPU frames of the same hardware frames context
    /// (`encode_gpu`).
    pub fn open_gpu(
        candidates: &[Candidate],
        first: &GpuFrame,
        fps: u32,
    ) -> Result<Self, EncodeError> {
        let frames = gpu::frames_of(&first.frame)
            .ok_or_else(|| EncodeError::BadFrame("GPU frame without frames context".into()))?;
        let own: Vec<Candidate> = candidates
            .iter()
            .filter(|c| c.backend == first.backend)
            .cloned()
            .collect();
        let pixel = first.frame.format();
        Self::open_inner(
            &own,
            first.width(),
            first.height(),
            first.width(),
            first.height(),
            fps,
            Some((&frames, pixel)),
        )
    }

    fn open_inner(
        candidates: &[Candidate],
        src_width: u32,
        src_height: u32,
        width: u32,
        height: u32,
        fps: u32,
        gpu_input: Option<(&BufRef, Pixel)>,
    ) -> Result<Self, EncodeError> {
        init()?;
        if src_width == 0 || src_height == 0 || width == 0 || height == 0 || fps == 0 {
            return Err(EncodeError::BadFrame("zero width, height or fps".into()));
        }
        let mut attempts = Vec::new();
        for c in candidates {
            // CPU frames for VA-API go through an upload frames context.
            let upload = match (gpu_input, c.backend) {
                (None, Backend::Vaapi) => match gpu::vaapi_upload_frames(c.vendor, width, height) {
                    Ok(f) => Some(f),
                    Err(e) => {
                        attempts.push(format!("{}: {e}", c.encoder));
                        continue;
                    }
                },
                _ => None,
            };
            let hw = gpu_input.or(upload.as_ref().map(|f| (f, Pixel::VAAPI)));
            for options in &c.option_sets {
                match open_one(c, options, width, height, fps, hw) {
                    Ok(enc) => {
                        let mut params = StreamParams {
                            parameters: codec::Parameters::from(&enc),
                            time_base: Rational(1, TIME_BASE_DEN),
                            title: None,
                        };
                        // An AV1 encoder may code more than the requested
                        // size. The extradata tells how much. Without it,
                        // the first packet does.
                        let av1 = c.codec == Codec::Av1;
                        let mut crop_pending = av1;
                        if av1
                            && let Some((r, b)) =
                                av1_padding(extradata(&params.parameters), width, height)
                        {
                            params.set_crop(r, b)?;
                            crop_pending = false;
                        }
                        return Ok(Self {
                            enc,
                            candidate: c.clone(),
                            options: options.clone(),
                            src_width,
                            src_height,
                            width,
                            height,
                            input: encoder_input(c.backend),
                            frame_duration: i64::from(TIME_BASE_DEN) / i64::from(fps),
                            scaler: None,
                            params,
                            crop_pending,
                            params_changed: false,
                            upload,
                            gpu: gpu_input.is_some(),
                        });
                    }
                    Err(e) => attempts.push(format!("{} {:?}: {e}", c.encoder, options)),
                }
            }
        }
        Err(EncodeError::NoEncoder(attempts))
    }

    /// `true` if the encoder takes GPU frames (`encode_gpu`).
    pub fn is_gpu(&self) -> bool {
        self.gpu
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

    /// The stream parameters, if they changed after the open. An AV1
    /// encoder without a sequence header in the extradata learns the crop
    /// from its first packet. Call this after each encode and give the
    /// result to the muxer in place of the first parameters. Returns `Some`
    /// once for each change.
    pub fn take_changed_params(&mut self) -> Option<StreamParams> {
        std::mem::take(&mut self.params_changed).then(|| self.params.clone())
    }

    /// Encode one GPU frame. Returns the packets the encoder has ready.
    pub fn encode_gpu(&mut self, mut f: GpuFrame) -> Result<Vec<EncodedPacket>, EncodeError> {
        if !self.gpu {
            return Err(EncodeError::BadFrame("the encoder takes CPU frames".into()));
        }
        if f.width() != self.width || f.height() != self.height {
            return Err(EncodeError::BadFrame(format!(
                "frame {}x{} does not match encoder {}x{}",
                f.width(),
                f.height(),
                self.width,
                self.height
            )));
        }
        // The encoder is bound to the frames context that it opened with.
        // An importer that builds a new context (VA-API, after a change of
        // the source format) needs a new encoder.
        // SAFETY: both pointers come from valid contexts and are only
        // compared, not dereferenced beyond the `data` field read.
        let same_frames = unsafe {
            let enc_ctx = (*self.enc.as_ptr()).hw_frames_ctx;
            let frame_ctx = (*f.frame.as_ptr()).hw_frames_ctx;
            !enc_ctx.is_null() && !frame_ctx.is_null() && (*enc_ctx).data == (*frame_ctx).data
        };
        if !same_frames {
            return Err(EncodeError::BadFrame(
                "the frames context of the GPU frame changed".into(),
            ));
        }
        f.frame.set_pts(Some(f.pts_ns / 1000));
        self.enc.send_frame(&f.frame)?;
        self.drain()
    }

    /// Encode one frame. Returns the packets the encoder has ready.
    pub fn encode(&mut self, f: &VideoFrame<'_>) -> Result<Vec<EncodedPacket>, EncodeError> {
        if self.gpu {
            return Err(EncodeError::BadFrame("the encoder takes GPU frames".into()));
        }
        if f.width != self.src_width || f.height != self.src_height {
            return Err(EncodeError::BadFrame(format!(
                "frame {}x{} does not match encoder input {}x{}",
                f.width, f.height, self.src_width, self.src_height
            )));
        }
        let src = fill_frame(f)?;
        let mut out = if src.format() == self.input
            && self.src_width == self.width
            && self.src_height == self.height
        {
            src
        } else {
            let scaler = match &mut self.scaler {
                Some(s) if s.src == src.format() => s,
                slot => slot.insert(Scaler {
                    src: src.format(),
                    ctx: scaling::Context::get(
                        src.format(),
                        self.src_width,
                        self.src_height,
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
        if let Some(frames) = &self.upload {
            out = gpu::upload(frames, &out).map_err(|e| EncodeError::Hw(e.msg))?;
        }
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
                    if self.crop_pending
                        && let Some((r, b)) =
                            av1_padding(pkt.data().unwrap_or_default(), self.width, self.height)
                    {
                        self.params.set_crop(r, b)?;
                        self.params_changed = true;
                        self.crop_pending = false;
                    }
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

    /// Encode one frame with a software AV1 encoder. Returns the extradata
    /// and the first packet. `None` when no AV1 encoder is installed.
    fn av1_stream(w: u32, h: u32) -> Option<(Vec<u8>, Vec<u8>)> {
        use crate::backend::EncoderOptions;
        init().unwrap();
        let name = ["libsvtav1", "libaom-av1"]
            .into_iter()
            .find(|n| encoder::find_by_name(n).is_some())?;
        let c = Candidate {
            encoder: if name == "libsvtav1" {
                "libsvtav1"
            } else {
                "libaom-av1"
            },
            backend: Backend::Software,
            codec: Codec::Av1,
            vendor: revry_core::Vendor::Nvidia,
            option_sets: vec![],
        };
        let opts: EncoderOptions = if name == "libsvtav1" {
            vec![("preset", "12".into())]
        } else {
            vec![("cpu-used", "8".into())]
        };
        let mut enc = open_one(&c, &opts, w, h, 30, None).unwrap();
        let par = codec::Parameters::from(&enc);
        let extra = extradata(&par).to_vec();
        let mut f = frame::Video::new(Pixel::YUV420P, w, h);
        for p in 0..3 {
            f.data_mut(p).fill(90);
        }
        let mut first = Vec::new();
        let mut pkt = ff::Packet::empty();
        for i in 0..4 {
            f.set_pts(Some(i * 33_333));
            enc.send_frame(&f).unwrap();
            if first.is_empty() && enc.receive_packet(&mut pkt).is_ok() {
                first = pkt.data().unwrap().to_vec();
            }
        }
        enc.send_eof().unwrap();
        while first.is_empty() && enc.receive_packet(&mut pkt).is_ok() {
            first = pkt.data().unwrap().to_vec();
        }
        Some((extra, first))
    }

    #[test]
    fn av1_padding_comes_from_the_sequence_header() {
        for (w, h) in [(1920, 1088), (1280, 720), (640, 360)] {
            let Some((extra, packet)) = av1_stream(w, h) else {
                return;
            };
            // The extradata or the first packet holds the header.
            let data = if crate::av1::coded_size(&extra).is_some() {
                extra
            } else {
                packet
            };
            assert_eq!(crate::av1::coded_size(&data), Some((w, h)), "{w}x{h}");
            // Same size as requested: no crop.
            assert_eq!(av1_padding(&data, w, h), Some((0, 0)));
        }
        // A request of 1920x1080 with a 1920x1088 coded picture.
        let Some((extra, packet)) = av1_stream(1920, 1088) else {
            return;
        };
        let data = if extra.is_empty() { packet } else { extra };
        assert_eq!(av1_padding(&data, 1920, 1080), Some((0, 8)));
        assert_eq!(av1_padding(&data, 1900, 1080), Some((20, 8)));
        assert_eq!(av1_padding(&[], 1920, 1080), None);
    }

    #[test]
    fn other_encoders_unchanged() {
        let o: EncoderOptions = vec![("preset", "ultrafast".into())];
        assert_eq!(open_options("libx264", &o), o);
        assert_eq!(open_options("hevc_nvenc", &o), o);
    }

    #[test]
    fn open_scaled_downscales_cpu_frames() {
        let c = Candidate {
            encoder: "libx264",
            backend: Backend::Software,
            codec: Codec::H264,
            vendor: revry_core::Vendor::Nvidia,
            option_sets: vec![vec![("preset", "ultrafast".into()), ("crf", "28".into())]],
        };
        let mut enc = Encoder::open_scaled(&[c], 640, 360, 320, 180, 30).expect("libx264 opens");
        // SAFETY: `parameters` holds a valid `AVCodecParameters`.
        let (out_w, out_h) = unsafe {
            let par = enc.stream_params().parameters.as_ptr();
            ((*par).width as u32, (*par).height as u32)
        };
        assert_eq!((out_w, out_h), (320, 180));

        let bgra = vec![128u8; 640 * 360 * 4];
        let mut packets = Vec::new();
        for i in 0..4i64 {
            let vf = VideoFrame {
                width: 640,
                height: 360,
                format: PixelFormat::Bgra,
                planes: vec![crate::frame::Plane {
                    data: &bgra,
                    stride: 640 * 4,
                }],
                pts_ns: i * 33_333_333,
            };
            packets.extend(enc.encode(&vf).expect("encode"));
        }
        packets.extend(enc.finish().expect("finish"));
        assert!(!packets.is_empty());
    }
}
