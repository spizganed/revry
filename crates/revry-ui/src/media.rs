//! FFmpeg work of the UI: clip facts, thumbnails, the timeline strip and
//! the video decoder of the player. Everything here runs off the UI thread.
//!
//! The player decodes with the GPU when it can (NVDEC through CUDA, else
//! VA-API) and copies each frame to memory. Then swscale scales it to the
//! size on screen and converts it to BGRA, and GPUI gets one image for each
//! frame. Without a GPU decoder the CPU decodes. The player has no audio
//! (muted by design).

use std::ffi::{c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, bounded, select, unbounded};
use ff::format::Pixel;
use ff::software::scaling;
use ff::{codec, ffi, frame, media};
use ffmpeg_next as ff;
use gpui_kit::RenderImage;

/// Initialize FFmpeg once and silence its log.
pub fn init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if let Err(err) = ff::init() {
            log::error!("FFmpeg init failed: {err}");
        }
        ff::util::log::set_level(ff::util::log::Level::Error);
    });
}

/// An FFmpeg error with the file it concerns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaError(pub String);

impl std::fmt::Display for MediaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<ff::Error> for MediaError {
    fn from(err: ff::Error) -> Self {
        Self(err.to_string())
    }
}

fn err(msg: &str) -> MediaError {
    MediaError(msg.to_string())
}

/// Container duration. `None` if the container does not say.
pub fn probe_duration(path: &Path) -> Option<Duration> {
    init();
    let ictx = ff::format::input(path).ok()?;
    let us = ictx.duration();
    (us > 0).then(|| Duration::from_micros(us as u64))
}

/// Fit `src` into `max`, keep the aspect ratio, round to even numbers.
pub fn fit(src: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let (sw, sh) = (src.0.max(1) as f64, src.1.max(1) as f64);
    let scale = (max.0 as f64 / sw).min(max.1 as f64 / sh).min(1.0);
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(sw * scale), even(sh * scale))
}

/// The GPU decoder API that a decoder uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwDecode {
    /// NVIDIA NVDEC through CUDA.
    Cuda,
    /// VA-API (AMD, Intel, and NVIDIA with a VA-API driver).
    Vaapi,
}

impl HwDecode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cuda => "NVDEC",
            Self::Vaapi => "VA-API",
        }
    }

    fn device_type(self) -> ffi::AVHWDeviceType {
        match self {
            Self::Cuda => ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            Self::Vaapi => ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        }
    }

    /// The APIs to try, in order. `REVRY_HWDEC` = `cuda`, `vaapi` or `none`
    /// selects one; without it the player tries CUDA, then VA-API.
    fn order() -> Vec<Self> {
        Self::order_for(std::env::var("REVRY_HWDEC").ok().as_deref())
    }

    fn order_for(value: Option<&str>) -> Vec<Self> {
        match value.map(str::to_ascii_lowercase).as_deref() {
            Some("none" | "off" | "software") => Vec::new(),
            Some("cuda" | "nvdec") => vec![Self::Cuda],
            Some("vaapi" | "va-api") => vec![Self::Vaapi],
            _ => vec![Self::Cuda, Self::Vaapi],
        }
    }
}

/// `get_format` callback: take the hardware format that `opaque` holds,
/// else let FFmpeg pick a software format.
unsafe extern "C" fn pick_hw_format(
    ctx: *mut ffi::AVCodecContext,
    formats: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    // SAFETY: FFmpeg gives a valid context and a list that ends with
    // AV_PIX_FMT_NONE. `opaque` holds the wanted format (set in `attach`).
    unsafe {
        let want = (*ctx).opaque as isize as c_int;
        let mut p = formats;
        while *p != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p as c_int == want {
                return *p;
            }
            p = p.add(1);
        }
        ffi::avcodec_default_get_format(ctx, formats)
    }
}

/// Attach a GPU device of `api` to a decoder context that is not open yet.
/// Returns the hardware pixel format, or `None` if the codec or the system
/// cannot use `api`.
fn attach_hw(ctx: &mut codec::context::Context, api: HwDecode) -> Option<Pixel> {
    // SAFETY: `ctx` is a valid, unopened codec context that we own. The
    // config list of the codec is static. The device reference that we
    // create is moved into the context (it frees it) or freed here.
    unsafe {
        let raw = ctx.as_mut_ptr();
        let codec = ffi::avcodec_find_decoder((*raw).codec_id);
        if codec.is_null() {
            return None;
        }
        let method = ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as c_int;
        let mut format = None;
        for i in 0.. {
            let config = ffi::avcodec_get_hw_config(codec, i);
            if config.is_null() {
                break;
            }
            if (*config).methods & method != 0 && (*config).device_type == api.device_type() {
                format = Some((*config).pix_fmt);
                break;
            }
        }
        let format = format?;
        let mut device: *mut ffi::AVBufferRef = std::ptr::null_mut();
        let rc = ffi::av_hwdevice_ctx_create(
            &mut device,
            api.device_type(),
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
        );
        if rc < 0 || device.is_null() {
            return None;
        }
        (*raw).hw_device_ctx = device;
        (*raw).opaque = format as c_int as isize as *mut c_void;
        (*raw).get_format = Some(pick_hw_format);
        Some(Pixel::from(format))
    }
}

struct VideoInput {
    ictx: ff::format::context::Input,
    index: usize,
    decoder: ff::decoder::Video,
    time_base: ff::Rational,
    start: i64,
    /// The GPU API and its pixel format, if the decoder uses one.
    hw: Option<(HwDecode, Pixel)>,
    /// Frame copied from GPU memory.
    download: frame::Video,
    /// Average frame duration.
    frame: Duration,
}

impl VideoInput {
    /// Open the best video stream. `hw` lists the GPU APIs to try; the
    /// first that opens is used, else the CPU decodes with `threads`.
    fn open(path: &Path, threads: usize, hw: &[HwDecode]) -> Result<Self, MediaError> {
        let ictx = ff::format::input(path)?;
        let stream = ictx
            .streams()
            .best(media::Type::Video)
            .ok_or_else(|| err("the file has no video stream"))?;
        let index = stream.index();
        let time_base = stream.time_base();
        let start = stream.start_time().max(0);
        let rate = stream.avg_frame_rate();
        let frame = if rate.numerator() > 0 && rate.denominator() > 0 {
            Duration::from_secs_f64(f64::from(rate.invert()))
        } else {
            Duration::from_micros(16_667)
        };
        let parameters = stream.parameters();
        for &api in hw {
            let mut ctx = codec::context::Context::from_parameters(parameters.clone())?;
            let Some(format) = attach_hw(&mut ctx, api) else {
                continue;
            };
            if let Ok(decoder) = ctx.decoder().video() {
                return Ok(Self {
                    ictx,
                    index,
                    decoder,
                    time_base,
                    start,
                    hw: Some((api, format)),
                    download: frame::Video::empty(),
                    frame,
                });
            }
        }
        let mut ctx = codec::context::Context::from_parameters(parameters)?;
        ctx.set_threading(codec::threading::Config {
            kind: codec::threading::Type::Frame,
            count: threads,
        });
        let decoder = ctx.decoder().video()?;
        Ok(Self {
            ictx,
            index,
            decoder,
            time_base,
            start,
            hw: None,
            download: frame::Video::empty(),
            frame,
        })
    }

    /// Decode only keyframes (the timeline strip needs nothing else).
    fn keyframes_only(&mut self) {
        // SAFETY: the decoder context is valid; `skip_frame` is a plain field.
        unsafe {
            (*self.decoder.as_mut_ptr()).skip_frame = ffi::AVDiscard::AVDISCARD_NONKEY;
        }
    }

    /// The frame in memory: `f` itself, or its copy from GPU memory.
    fn in_memory<'a>(&'a mut self, f: &'a frame::Video) -> Result<&'a frame::Video, MediaError> {
        match self.hw {
            Some((_, format)) if f.format() == format => {
                // SAFETY: both frames are valid; the copy allocates the
                // planes of `download`.
                let rc = unsafe {
                    ffi::av_frame_unref(self.download.as_mut_ptr());
                    ffi::av_hwframe_transfer_data(self.download.as_mut_ptr(), f.as_ptr(), 0)
                };
                if rc < 0 {
                    return Err(ff::Error::from(rc).into());
                }
                Ok(&self.download)
            }
            _ => Ok(f),
        }
    }

    fn duration(&self) -> Duration {
        let us = self.ictx.duration();
        Duration::from_micros(us.max(0) as u64)
    }

    /// Seek to the keyframe at or before `to` and drop decoder state.
    fn seek(&mut self, to: Duration) -> Result<(), MediaError> {
        let ts = i64::try_from(to.as_micros()).unwrap_or(i64::MAX);
        self.ictx.seek(ts, ..ts)?;
        self.decoder.flush();
        Ok(())
    }

    fn pts(&self, f: &frame::Video) -> Duration {
        let ts = f.timestamp().or(f.pts()).unwrap_or(self.start);
        ts_to_duration(ts, self.start, self.time_base)
    }

    /// Read packets until the decoder gives a frame. `Ok(None)` at the end.
    fn next_frame(
        &mut self,
        f: &mut frame::Video,
        eof_sent: &mut bool,
    ) -> Result<bool, MediaError> {
        loop {
            match self.decoder.receive_frame(f) {
                Ok(()) => return Ok(true),
                Err(ff::Error::Eof) => return Ok(false),
                Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => {}
                Err(e) => return Err(e.into()),
            }
            if *eof_sent {
                return Ok(false);
            }
            let mut packet = ff::Packet::empty();
            match packet.read(&mut self.ictx) {
                Ok(()) => {
                    if packet.stream() == self.index {
                        // A broken packet is skipped: the next keyframe
                        // recovers the picture.
                        let _ = self.decoder.send_packet(&packet);
                    }
                }
                Err(ff::Error::Eof) => {
                    self.decoder.send_eof()?;
                    *eof_sent = true;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// Converts decoded frames to packed pixels of one size.
struct Converter {
    /// Source format and size, and the largest output size.
    key: (Pixel, u32, u32, (u32, u32)),
    ctx: scaling::Context,
    out: (u32, u32),
}

impl Converter {
    fn run(
        slot: &mut Option<Converter>,
        f: &frame::Video,
        format: Pixel,
        max: (u32, u32),
    ) -> Result<frame::Video, MediaError> {
        let key = (f.format(), f.width(), f.height(), max);
        if slot.as_ref().is_none_or(|c| c.key != key) {
            let out = fit((key.1, key.2), max);
            let ctx = scaling::Context::get(
                key.0,
                key.1,
                key.2,
                format,
                out.0,
                out.1,
                scaling::Flags::BILINEAR,
            )?;
            *slot = Some(Converter { key, ctx, out });
        }
        let conv = slot.as_mut().expect("converter set above");
        let mut dst = frame::Video::new(format, conv.out.0, conv.out.1);
        conv.ctx.run(f, &mut dst)?;
        Ok(dst)
    }
}

/// Copy plane 0 of a packed frame into a tight buffer.
fn packed(f: &frame::Video, bytes_per_pixel: usize) -> Vec<u8> {
    let (w, h) = (f.width() as usize, f.height() as usize);
    let row = w * bytes_per_pixel;
    let stride = f.stride(0);
    let data = f.data(0);
    if stride == row {
        return data[..row * h].to_vec();
    }
    let mut out = Vec::with_capacity(row * h);
    for y in 0..h {
        out.extend_from_slice(&data[y * stride..y * stride + row]);
    }
    out
}

/// Write a PNG thumbnail of the frame at 10 % of the clip (at most 2 s in).
pub fn thumbnail(path: &Path, out: &Path, max: (u32, u32)) -> Result<(), MediaError> {
    init();
    let mut input = VideoInput::open(path, 1, &[])?;
    let at = (input.duration() / 10).min(Duration::from_secs(2));
    if !at.is_zero() {
        // A failed seek still gives the first frame.
        let _ = input.seek(at);
    }
    let mut f = frame::Video::empty();
    let mut eof = false;
    if !input.next_frame(&mut f, &mut eof)? {
        return Err(err("the file has no video frames"));
    }
    let mut conv = None;
    let rgb = Converter::run(&mut conv, &f, Pixel::RGB24, max)?;
    save_png(&rgb, out)
}

/// Facts about an opened video.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub duration: Duration,
    /// Average frame duration (one frame step).
    pub frame: Duration,
    /// The GPU decoder, or `None` for the CPU.
    pub hw: Option<HwDecode>,
}

/// A decoded frame, ready for GPUI.
#[derive(Clone)]
pub struct VideoFrame {
    /// The seek generation that made this frame.
    pub generation: u64,
    pub pts: Duration,
    pub image: Arc<RenderImage>,
}

pub enum DecoderEvent {
    Opened(VideoInfo),
    Frame(VideoFrame),
    /// The last frame of `generation` was sent.
    End(u64),
    Failed(String),
}

enum Command {
    Seek {
        to: Duration,
        generation: u64,
    },
    /// New largest picture size in pixels. Later frames use it.
    Resize((u32, u32)),
    Stop,
}

/// Frames that the decoder can be ahead of the clock.
const QUEUE: usize = 6;

/// A decoder thread for one clip. It decodes ahead into a small queue and
/// waits when the queue is full. Drop stops the thread.
pub struct Decoder {
    commands: Sender<Command>,
    events: Receiver<DecoderEvent>,
    thread: Option<JoinHandle<()>>,
}

impl Decoder {
    /// Start decoding `path` from 0. Frames are scaled down to fit `max`
    /// and carry `generation` until the first seek.
    pub fn open(path: PathBuf, max: (u32, u32), generation: u64) -> Self {
        let (commands, command_rx) = unbounded();
        let (event_tx, events) = bounded(QUEUE);
        let thread = std::thread::Builder::new()
            .name("revry-ui-decode".into())
            .spawn(move || {
                if let Err(e) = decode_loop(&path, max, generation, &command_rx, &event_tx) {
                    let _ = event_tx.send(DecoderEvent::Failed(e.0));
                }
            })
            .ok();
        Self {
            commands,
            events,
            thread,
        }
    }

    /// Seek. Frames of older generations that are still queued must be
    /// ignored by the caller.
    pub fn seek(&self, to: Duration, generation: u64) {
        let _ = self.commands.send(Command::Seek { to, generation });
    }

    /// Scale later frames to fit `max` (the picture size on screen).
    pub fn resize(&self, max: (u32, u32)) {
        let _ = self.commands.send(Command::Resize(max));
    }

    pub fn try_next(&self) -> Option<DecoderEvent> {
        self.events.try_recv().ok()
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        // Drain queued events so a blocked send returns; detach the handle
        // so dropping a decoder never blocks the UI thread.
        while self.events.try_recv().is_ok() {}
        self.thread.take();
    }
}

/// What the loop does after a command.
enum Next {
    Continue,
    Stop,
}

/// Decoder loop state that commands change.
struct LoopState {
    generation: u64,
    skip_before: Duration,
    eof: bool,
    max: (u32, u32),
}

fn apply(cmd: Command, input: &mut VideoInput, st: &mut LoopState) -> Result<Next, MediaError> {
    match cmd {
        Command::Stop => Ok(Next::Stop),
        Command::Resize(max) => {
            st.max = max;
            Ok(Next::Continue)
        }
        Command::Seek { to, generation } => {
            input.seek(to)?;
            st.generation = generation;
            st.skip_before = to;
            st.eof = false;
            Ok(Next::Continue)
        }
    }
}

fn decode_loop(
    path: &Path,
    max: (u32, u32),
    generation: u64,
    commands: &Receiver<Command>,
    events: &Sender<DecoderEvent>,
) -> Result<(), MediaError> {
    init();
    let mut input = VideoInput::open(path, 0, &HwDecode::order())?;
    let mut info = VideoInfo {
        width: input.decoder.width(),
        height: input.decoder.height(),
        duration: input.duration(),
        frame: input.frame,
        hw: input.hw.map(|(api, _)| api),
    };
    let mut st = LoopState {
        generation,
        skip_before: Duration::ZERO,
        eof: false,
        max,
    };
    let mut conv = None;
    let mut f = frame::Video::empty();
    let mut opened = false;

    loop {
        while let Ok(cmd) = commands.try_recv() {
            if let Next::Stop = apply(cmd, &mut input, &mut st)? {
                return Ok(());
            }
        }
        let got = match input.next_frame(&mut f, &mut st.eof) {
            Ok(got) => got,
            // A GPU decoder that fails before its first frame (an
            // unsupported profile, a busy device) falls back to the CPU.
            Err(e) if input.hw.is_some() && !opened => {
                log::warn!("GPU decode failed ({e}); using the CPU");
                input = VideoInput::open(path, 0, &[])?;
                info.hw = None;
                st.eof = false;
                continue;
            }
            Err(e) => return Err(e),
        };
        if !opened {
            // Send the facts with the first frame, so they name the decoder
            // that really works.
            opened = true;
            if events.send(DecoderEvent::Opened(info)).is_err() {
                return Ok(());
            }
        }
        if !got {
            if events.send(DecoderEvent::End(st.generation)).is_err() {
                return Ok(());
            }
            // Wait at the end for a seek or a stop.
            let Ok(cmd) = commands.recv() else {
                return Ok(());
            };
            if let Next::Stop = apply(cmd, &mut input, &mut st)? {
                return Ok(());
            }
            continue;
        }
        let pts = input.pts(&f);
        // After a seek, frames before the target are decoded but not shown.
        // Half a frame of slack keeps the frame that is on screen at `to`.
        if pts + input.frame / 2 < st.skip_before {
            continue;
        }
        let max = st.max;
        let bgra = {
            let src = input.in_memory(&f)?;
            Converter::run(&mut conv, src, Pixel::BGRA, max)?
        };
        let Some(buffer) =
            image::RgbaImage::from_raw(bgra.width(), bgra.height(), packed(&bgra, 4))
        else {
            return Err(err("bad frame buffer"));
        };
        let image = Arc::new(RenderImage::new([image::Frame::new(buffer)]));
        let event = DecoderEvent::Frame(VideoFrame {
            generation: st.generation,
            pts,
            image,
        });
        select! {
            send(events, event) -> res => if res.is_err() { return Ok(()) },
            recv(commands) -> cmd => {
                let Ok(cmd) = cmd else { return Ok(()) };
                if let Next::Stop = apply(cmd, &mut input, &mut st)? {
                    return Ok(());
                }
            }
        }
    }
}

/// One audio track of a clip.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioTrack {
    /// Stream index in the file.
    pub stream: usize,
    /// The track title that the daemon writes ("Game", "Mic"), else
    /// "Track N".
    pub title: String,
    /// Bitrate in bit/s, if the file says.
    pub bitrate: Option<u64>,
}

/// Facts about a clip for the editor.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClipFacts {
    pub duration: Duration,
    pub audio: Vec<AudioTrack>,
}

/// Read the audio tracks and the duration of a clip.
pub fn clip_facts(path: &Path) -> Result<ClipFacts, MediaError> {
    init();
    let ictx = ff::format::input(path)?;
    let duration = Duration::from_micros(ictx.duration().max(0) as u64);
    let audio = ictx
        .streams()
        .filter(|s| s.parameters().medium() == media::Type::Audio)
        .enumerate()
        .map(|(n, s)| {
            let title = revry_encode::stream_title(&s.metadata())
                .unwrap_or_else(|| format!("Track {}", n + 1));
            // SAFETY: `codecpar` is valid while the input is open.
            let rate = unsafe { (*s.parameters().as_ptr()).bit_rate };
            AudioTrack {
                stream: s.index(),
                title,
                bitrate: u64::try_from(rate).ok().filter(|r| *r > 0),
            }
        })
        .collect();
    Ok(ClipFacts { duration, audio })
}

fn ts_to_duration(ts: i64, start: i64, tb: ff::Rational) -> Duration {
    if tb.denominator() <= 0 || tb.numerator() <= 0 {
        return Duration::ZERO;
    }
    let secs = ts.saturating_sub(start).max(0) as f64 * f64::from(tb);
    Duration::try_from_secs_f64(secs).unwrap_or(Duration::ZERO)
}

/// Keyframe times of the video stream, sorted. The container index is used
/// when it has entries (Matroska cues, MP4 sample table); else the packets
/// are read. `cancel` stops a long read and gives what is known.
pub fn keyframes(path: &Path, cancel: &AtomicBool) -> Result<Vec<Duration>, MediaError> {
    init();
    let mut ictx = ff::format::input(path)?;
    let (index, tb, start) = {
        let s = ictx
            .streams()
            .best(media::Type::Video)
            .ok_or_else(|| err("the file has no video stream"))?;
        (s.index(), s.time_base(), s.start_time().max(0))
    };
    let to_time = |ts: i64| ts_to_duration(ts, start, tb);
    let mut out = Vec::new();
    // SAFETY: the stream pointer is valid while `ictx` lives. The index
    // entries belong to the stream and stay valid until the next read.
    unsafe {
        let st = *(*ictx.as_ptr()).streams.add(index);
        let n = ffi::avformat_index_get_entries_count(st);
        for i in 0..n {
            let e = ffi::avformat_index_get_entry(st, i);
            if !e.is_null() && (*e).flags() & ffi::AVINDEX_KEYFRAME != 0 {
                out.push(to_time((*e).timestamp));
            }
        }
    }
    if out.len() < 2 {
        out.clear();
        for (s, packet) in ictx.packets() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if s.index() == index && packet.is_key() {
                out.push(to_time(packet.pts().or(packet.dts()).unwrap_or(start)));
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Write `count` PNG frames for the timeline strip, evenly over the clip
/// (the keyframe at or before the middle of each slot). `done(n, result)`
/// gets each frame as it is ready. Existing files are reused. `cancel`
/// stops the work.
pub fn strip(
    path: &Path,
    outs: &[PathBuf],
    max: (u32, u32),
    cancel: &AtomicBool,
    done: &mut dyn FnMut(usize, Result<PathBuf, MediaError>),
) -> Result<(), MediaError> {
    init();
    let mut input = VideoInput::open(path, 1, &[])?;
    input.keyframes_only();
    let duration = input.duration();
    let count = outs.len().max(1) as u32;
    let mut conv = None;
    let mut f = frame::Video::empty();
    for (n, out) in outs.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        if out.exists() {
            done(n, Ok(out.clone()));
            continue;
        }
        let at = duration.mul_f64((n as f64 + 0.5) / f64::from(count));
        let result = (|| {
            input.seek(at)?;
            let mut eof = false;
            if !input.next_frame(&mut f, &mut eof)? {
                return Err(err("no frame"));
            }
            let rgb = Converter::run(&mut conv, &f, Pixel::RGB24, max)?;
            save_png(&rgb, out)?;
            Ok(out.clone())
        })();
        done(n, result);
    }
    Ok(())
}

fn save_png(rgb: &frame::Video, out: &Path) -> Result<(), MediaError> {
    let image = image::RgbImage::from_raw(rgb.width(), rgb.height(), packed(rgb, 3))
        .ok_or_else(|| err("bad image buffer"))?;
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| MediaError(e.to_string()))?;
    }
    let tmp = out.with_extension("png.tmp");
    image
        .save_with_format(&tmp, image::ImageFormat::Png)
        .map_err(|e| MediaError(e.to_string()))?;
    std::fs::rename(&tmp, out).map_err(|e| MediaError(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_aspect_and_even_sizes() {
        assert_eq!(fit((1920, 1080), (1920, 1080)), (1920, 1080));
        assert_eq!(fit((3840, 2160), (1920, 1080)), (1920, 1080));
        assert_eq!(fit((1920, 1080), (160, 90)), (160, 90));
        assert_eq!(fit((1080, 1920), (160, 90)), (50, 90));
        assert_eq!(fit((1280, 720), (1920, 1080)), (1280, 720));
    }

    #[test]
    fn hw_order_follows_the_environment_value() {
        assert_eq!(
            HwDecode::order_for(None),
            vec![HwDecode::Cuda, HwDecode::Vaapi]
        );
        assert_eq!(HwDecode::order_for(Some("none")), Vec::new());
        assert_eq!(HwDecode::order_for(Some("VAAPI")), vec![HwDecode::Vaapi]);
        assert_eq!(HwDecode::order_for(Some("cuda")), vec![HwDecode::Cuda]);
    }

    #[test]
    fn ts_to_duration_handles_malformed_time_base() {
        assert_eq!(
            ts_to_duration(100, 0, ff::Rational::new(1, 0)),
            Duration::ZERO
        );
        assert_eq!(
            ts_to_duration(100, 0, ff::Rational::new(-1, 30)),
            Duration::ZERO
        );
        assert_eq!(
            ts_to_duration(100, 0, ff::Rational::new(0, 1)),
            Duration::ZERO
        );
        assert_eq!(
            ts_to_duration(90_000, 0, ff::Rational::new(1, 90_000)),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn decoder_drop_does_not_block_on_stuck_thread() {
        let (commands, _command_rx) = unbounded();
        let (_event_tx, events) = bounded(QUEUE);
        let thread = std::thread::spawn(|| std::thread::sleep(Duration::from_secs(5)));
        let decoder = Decoder {
            commands,
            events,
            thread: Some(thread),
        };
        let t0 = std::time::Instant::now();
        drop(decoder);
        assert!(t0.elapsed() < Duration::from_millis(200));
    }
}
