//! Raw video frames and encoded packets.

use std::sync::Arc;

/// Denominator of the fixed time base: all packet times are microseconds.
pub const TIME_BASE_DEN: i32 = 1_000_000;

/// Pixel format of a raw frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Y plane, then an interleaved UV plane at half size.
    Nv12,
    /// One plane, 4 bytes per pixel.
    Bgra,
}

/// One plane of a CPU frame buffer.
#[derive(Debug, Clone, Copy)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    /// Bytes from the start of one row to the start of the next row.
    pub stride: usize,
}

/// A raw video frame in a CPU buffer.
///
/// DMA-BUF and hardware frames come with the zero-copy capture path.
/// They will use a separate input type, not this one.
#[derive(Debug, Clone)]
pub struct VideoFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    /// Presentation time in nanoseconds. Must increase.
    pub pts_ns: i64,
    pub planes: Vec<Plane<'a>>,
}

/// One encoded packet. Times use the fixed time base (`TIME_BASE_DEN`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPacket {
    /// Index into the stream list given to the muxer. Video is 0.
    pub stream_index: usize,
    /// Shared data: a clone costs one reference count increment.
    pub data: Arc<[u8]>,
    pub pts: i64,
    pub dts: i64,
    pub duration: i64,
    pub keyframe: bool,
}
