//! Captured frame to encoder frame.
//!
//! SHM frames in BGRA order (`XRGB8888`, `ARGB8888`) and NV12 go to the
//! encoder with no copy. Other packed 4-byte orders are reordered to BGRA
//! in a scratch buffer. DMA-BUF frames do not go through
//! [`to_video_frame`]: [`to_dmabuf`] describes them for the GPU importer.

use std::os::fd::AsFd;

use revry_capture::frame::drm;
use revry_capture::{CapturedFrame, FrameData};
use revry_encode::gpu::{DmaBuf, DmaBufPlane};
use revry_encode::{PixelFormat, Plane, VideoFrame};

/// Why a frame cannot go to the encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConvertError {
    /// A DMA-BUF frame. The CPU path cannot read it: use [`to_dmabuf`].
    DmaBuf,
    UnsupportedFormat(u32),
    /// The buffer is smaller than the size and stride need.
    Short,
}

/// Byte positions of B, G, R in one pixel of a packed DRM format, or
/// `None` for formats that are not packed 4-byte RGB.
fn bgr_offsets(fourcc: u32) -> Option<[usize; 3]> {
    match fourcc {
        drm::XRGB8888 | drm::ARGB8888 => Some([0, 1, 2]),
        drm::XBGR8888 | drm::ABGR8888 => Some([2, 1, 0]),
        drm::BGRX8888 | drm::BGRA8888 => Some([3, 2, 1]),
        drm::RGBX8888 | drm::RGBA8888 => Some([1, 2, 3]),
        _ => None,
    }
}

/// Describes a DMA-BUF frame for the GPU importer. `None` for an SHM frame
/// or a DMA-BUF frame whose plane lists do not agree.
pub fn to_dmabuf(f: &CapturedFrame) -> Option<DmaBuf<'_>> {
    let FrameData::DmaBuf {
        fds,
        offsets,
        strides,
        modifier,
        ..
    } = &f.data
    else {
        return None;
    };
    if fds.is_empty() || fds.len() != offsets.len() || fds.len() != strides.len() {
        return None;
    }
    let planes = fds
        .iter()
        .zip(offsets)
        .zip(strides)
        .map(|((fd, &offset), &pitch)| DmaBufPlane {
            fd: fd.as_fd(),
            offset,
            pitch,
        })
        .collect();
    Some(DmaBuf {
        width: f.width,
        height: f.height,
        fourcc: f.format,
        modifier: *modifier,
        planes,
    })
}

/// Make an encoder frame from `f`. `scratch` holds reordered pixels when
/// the source order is not BGRA; keep it between calls to avoid an
/// allocation for each frame.
pub fn to_video_frame<'a>(
    f: &'a CapturedFrame,
    scratch: &'a mut Vec<u8>,
) -> Result<VideoFrame<'a>, ConvertError> {
    let FrameData::Shm { bytes, stride } = &f.data else {
        return Err(ConvertError::DmaBuf);
    };
    let (w, h, stride) = (f.width as usize, f.height as usize, *stride as usize);
    let pts_ns = i64::try_from(f.pts_ns).unwrap_or(i64::MAX);
    if f.format == drm::NV12 {
        let y_len = stride * h;
        let uv_rows = h.div_ceil(2);
        if stride < w || bytes.len() < y_len + stride * (uv_rows - 1) + w.div_ceil(2) * 2 {
            return Err(ConvertError::Short);
        }
        let (y, uv) = bytes.split_at(y_len);
        return Ok(VideoFrame {
            width: f.width,
            height: f.height,
            format: PixelFormat::Nv12,
            pts_ns,
            planes: vec![Plane { data: y, stride }, Plane { data: uv, stride }],
        });
    }
    let order = bgr_offsets(f.format).ok_or(ConvertError::UnsupportedFormat(f.format))?;
    if h == 0 || stride < w * 4 || bytes.len() < stride * (h - 1) + w * 4 {
        return Err(ConvertError::Short);
    }
    let data: &[u8] = if order == [0, 1, 2] {
        bytes
    } else {
        scratch.clear();
        scratch.resize(w * 4 * h, 0);
        for y in 0..h {
            let src = &bytes[y * stride..y * stride + w * 4];
            let dst = &mut scratch[y * w * 4..(y + 1) * w * 4];
            for (d, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0)
            {
                d[0] = s[order[0]];
                d[1] = s[order[1]];
                d[2] = s[order[2]];
                d[3] = 255;
            }
        }
        scratch
    };
    let stride = if order == [0, 1, 2] { stride } else { w * 4 };
    Ok(VideoFrame {
        width: f.width,
        height: f.height,
        format: PixelFormat::Bgra,
        pts_ns,
        planes: vec![Plane { data, stride }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn shm(format: u32, w: u32, h: u32, stride: u32, bytes: Vec<u8>) -> CapturedFrame {
        CapturedFrame {
            width: w,
            height: h,
            format,
            spa_format: None,
            pts_ns: 42,
            data: FrameData::Shm {
                bytes: Arc::new(bytes),
                stride,
            },
        }
    }

    #[test]
    fn bgra_passes_through() {
        let f = shm(drm::XRGB8888, 2, 2, 12, vec![7; 24]);
        let mut s = Vec::new();
        let v = to_video_frame(&f, &mut s).unwrap();
        assert_eq!(v.format, PixelFormat::Bgra);
        assert_eq!(v.planes[0].stride, 12);
        assert_eq!(v.pts_ns, 42);
        assert!(s.is_empty());
    }

    #[test]
    fn rgbx_is_reordered() {
        // One pixel: R=1 G=2 B=3 X=4, then stride padding.
        let f = shm(drm::XBGR8888, 1, 1, 8, vec![1, 2, 3, 4, 0, 0, 0, 0]);
        let mut s = Vec::new();
        let v = to_video_frame(&f, &mut s).unwrap();
        assert_eq!(v.planes[0].data, &[3, 2, 1, 255]);
        assert_eq!(v.planes[0].stride, 4);
    }

    #[test]
    fn nv12_splits_planes() {
        let (w, h) = (4u32, 2u32);
        let f = shm(drm::NV12, w, h, 4, vec![0; 8 + 4]);
        let mut s = Vec::new();
        let v = to_video_frame(&f, &mut s).unwrap();
        assert_eq!(v.format, PixelFormat::Nv12);
        assert_eq!(v.planes.len(), 2);
        assert_eq!(v.planes[0].data.len(), 8);
        assert_eq!(v.planes[1].data.len(), 4);
    }

    #[test]
    fn rejects_short_dmabuf_and_unknown() {
        let mut s = Vec::new();
        let f = shm(drm::XRGB8888, 4, 4, 16, vec![0; 10]);
        assert_eq!(to_video_frame(&f, &mut s).unwrap_err(), ConvertError::Short);
        let f = shm(0x1234, 1, 1, 4, vec![0; 4]);
        assert!(matches!(
            to_video_frame(&f, &mut s),
            Err(ConvertError::UnsupportedFormat(0x1234))
        ));
        let f = dmabuf_frame(Vec::new());
        assert_eq!(
            to_video_frame(&f, &mut s).unwrap_err(),
            ConvertError::DmaBuf
        );
    }

    fn dmabuf_frame(fds: Vec<std::os::fd::OwnedFd>) -> CapturedFrame {
        let n = fds.len();
        CapturedFrame {
            width: 8,
            height: 4,
            format: drm::XRGB8888,
            spa_format: None,
            pts_ns: 0,
            data: FrameData::DmaBuf {
                fds,
                offsets: vec![16; n],
                strides: vec![32; n],
                modifier: 5,
                hold: None,
            },
        }
    }

    #[test]
    fn dmabuf_frame_becomes_an_import_description() {
        let fd = std::fs::File::open("/dev/null").unwrap().into();
        let f = dmabuf_frame(vec![fd]);
        let d = to_dmabuf(&f).unwrap();
        assert_eq!((d.width, d.height, d.modifier), (8, 4, 5));
        assert_eq!(d.fourcc, drm::XRGB8888);
        assert_eq!((d.planes[0].offset, d.planes[0].pitch), (16, 32));
        // No planes, and an SHM frame, give no description.
        assert!(to_dmabuf(&dmabuf_frame(Vec::new())).is_none());
        assert!(to_dmabuf(&shm(drm::XRGB8888, 1, 1, 4, vec![0; 4])).is_none());
    }
}
