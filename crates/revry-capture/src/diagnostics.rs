//! Format and modifier diagnostics, and the pure buffer path selection.
//!
//! The rule from the spec: capture never black-screens or crashes when a
//! DMA-BUF import fails. [`select_path`] holds that rule. It has no I/O, so
//! the unit tests cover every branch.

use crate::frame::{drm, fourcc_name};

/// Raw `spa_video_format` values (from `spa/param/video/raw.h`).
pub mod spa_format {
    pub const RGBX: u32 = 7;
    pub const BGRX: u32 = 8;
    pub const XRGB: u32 = 9;
    pub const XBGR: u32 = 10;
    pub const RGBA: u32 = 11;
    pub const BGRA: u32 = 12;
    pub const ARGB: u32 = 13;
    pub const ABGR: u32 = 14;
    pub const NV12: u32 = 23;
}

/// Maps a raw SPA video format to a DRM fourcc. SPA names give the memory
/// byte order. DRM names give the order of a little-endian word.
pub fn spa_to_drm_fourcc(spa: u32) -> Option<u32> {
    Some(match spa {
        spa_format::BGRX => drm::XRGB8888,
        spa_format::BGRA => drm::ARGB8888,
        spa_format::RGBX => drm::XBGR8888,
        spa_format::RGBA => drm::ABGR8888,
        spa_format::XRGB => drm::BGRX8888,
        spa_format::ARGB => drm::BGRA8888,
        spa_format::XBGR => drm::RGBX8888,
        spa_format::ABGR => drm::RGBA8888,
        spa_format::NV12 => drm::NV12,
        _ => return None,
    })
}

/// Memory type of one PipeWire buffer (`SPA_DATA_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferDataType {
    /// `SPA_DATA_MemPtr`: a plain pointer to memory.
    MemPtr,
    /// `SPA_DATA_MemFd`: a memfd that PipeWire maps for us.
    MemFd,
    /// `SPA_DATA_DmaBuf`: a GPU buffer fd.
    DmaBuf,
    /// Any other value (`Invalid`, `MemId`, `SyncObj`, ...).
    Other(u32),
}

impl BufferDataType {
    /// Converts a raw `spa_data_type` value.
    pub fn from_raw(raw: u32) -> Self {
        match raw {
            1 => Self::MemPtr,
            2 => Self::MemFd,
            3 => Self::DmaBuf,
            other => Self::Other(other),
        }
    }
}

/// What the backend does with one buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturePath {
    /// Pass the DMA-BUF fds to the consumer.
    DmaBuf,
    /// Copy the mapped CPU memory out.
    Shm,
    /// Drop this buffer. The consumer keeps the last good frame.
    Skip,
    /// Drop this buffer and renegotiate the stream with SHM formats only.
    RenegotiateShm,
    /// The buffer cannot give a correct image. The capture stops with an
    /// error, so the output never goes black without a reason.
    Fail,
}

/// Stream state that the selection needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NegotiatedParams {
    /// Modifier of the negotiated format. `None` if the format has no
    /// modifier property (an SHM format).
    pub modifier: Option<u64>,
    /// The consumer reported that a DMA-BUF import failed.
    pub dmabuf_import_failed: bool,
    /// The producer accepted the SHM-first formats (`update_params`
    /// returned success). This does not need a new Format param: a producer
    /// that has only DMA-BUF keeps its format.
    pub shm_renegotiated: bool,
}

/// Facts about one buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferInfo {
    pub data_type: BufferDataType,
    /// PipeWire mapped the memory (the data pointer is not null).
    pub mapped: bool,
    /// The chunk has the `SPA_CHUNK_FLAG_CORRUPTED` flag.
    pub corrupted: bool,
    /// Size of the valid data in the chunk.
    pub chunk_size: u32,
}

/// Result of [`select_path`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathDecision {
    pub path: CapturePath,
    /// Short reason for logs and diagnostics.
    pub reason: &'static str,
}

/// Selects the path for one buffer.
///
/// - A corrupted buffer is skipped.
/// - MemFd and MemPtr buffers use the SHM path if they are mapped and not empty.
/// - A DMA-BUF buffer causes a renegotiation to SHM if the consumer reported
///   an import failure, or if the modifier is missing or
///   `DRM_FORMAT_MOD_INVALID` (the NVIDIA failure case).
/// - After one SHM renegotiation, the producer offers DMA-BUF only, and a
///   second renegotiation cannot help. A DMA-BUF buffer that is still not
///   usable (import failure, no modifier or `DRM_FORMAT_MOD_INVALID`) is
///   copied out on the SHM path if PipeWire mapped it and the layout is
///   linear (LINEAR, or the implicit modifier that a CPU map gives
///   linearly). Else the capture fails with an error. A usable DMA-BUF
///   (explicit modifier, no import failure) passes through.
/// - Other data types are skipped.
pub fn select_path(params: &NegotiatedParams, buf: &BufferInfo) -> PathDecision {
    let decide = |path, reason| PathDecision { path, reason };
    if buf.corrupted {
        return decide(CapturePath::Skip, "chunk flagged corrupted");
    }
    match buf.data_type {
        BufferDataType::MemFd | BufferDataType::MemPtr => {
            if !buf.mapped {
                decide(CapturePath::Skip, "SHM buffer not mapped")
            } else if buf.chunk_size == 0 {
                decide(CapturePath::Skip, "SHM buffer empty")
            } else {
                decide(CapturePath::Shm, "SHM buffer")
            }
        }
        BufferDataType::DmaBuf => {
            let unusable = params.dmabuf_import_failed
                || matches!(params.modifier, None | Some(drm::MOD_INVALID));
            if params.shm_renegotiated {
                if !unusable {
                    decide(CapturePath::DmaBuf, "DMA-BUF with explicit modifier")
                } else if !buf.mapped {
                    decide(
                        CapturePath::Fail,
                        "producer offers DMA-BUF only, the buffer is not usable and not CPU-mappable",
                    )
                } else if matches!(
                    params.modifier,
                    None | Some(drm::MOD_LINEAR) | Some(drm::MOD_INVALID)
                ) {
                    decide(
                        CapturePath::Shm,
                        "producer offers DMA-BUF only; copy out the mapped linear buffer",
                    )
                } else {
                    decide(
                        CapturePath::Fail,
                        "producer offers DMA-BUF only, the import failed and the modifier is tiled",
                    )
                }
            } else if params.dmabuf_import_failed {
                decide(
                    CapturePath::RenegotiateShm,
                    "consumer DMA-BUF import failed",
                )
            } else {
                match params.modifier {
                    None => decide(CapturePath::RenegotiateShm, "DMA-BUF without modifier"),
                    Some(drm::MOD_INVALID) => decide(
                        CapturePath::RenegotiateShm,
                        "DRM_FORMAT_MOD_INVALID (implicit modifier)",
                    ),
                    Some(_) => decide(CapturePath::DmaBuf, "DMA-BUF with explicit modifier"),
                }
            }
        }
        BufferDataType::Other(_) => decide(CapturePath::Skip, "unsupported buffer data type"),
    }
}

/// Byte range to copy out of a mapped SHM buffer.
///
/// `offset` and `size` come from the chunk, `maxsize` is the mapped length.
/// The range holds `height` rows of `stride` bytes. If the chunk size is
/// smaller, the range stops at the chunk end. Returns `None` if the range
/// does not fit in the mapping.
pub fn shm_copy_range(
    offset: u32,
    size: u32,
    stride: u32,
    height: u32,
    maxsize: u32,
) -> Option<std::ops::Range<usize>> {
    let start = offset as usize;
    let want = (stride as usize).checked_mul(height as usize)?;
    let len = if size == 0 {
        want
    } else {
        want.min(size as usize)
    };
    let end = start.checked_add(len)?;
    if len == 0 || end > maxsize as usize {
        return None;
    }
    Some(start..end)
}

/// Capture backend in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendKind {
    #[default]
    None,
    /// xdg-desktop-portal ScreenCast with PipeWire.
    Wayland,
    /// X11 MIT-SHM.
    X11,
}

/// Runtime capture diagnostics.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Diagnostics {
    pub backend: BackendKind,
    /// Raw SPA video format, if PipeWire negotiated one.
    pub spa_format: Option<u32>,
    /// DRM fourcc of the frames.
    pub drm_fourcc: Option<u32>,
    pub width: u32,
    pub height: u32,
    /// Negotiated modifier. `None` for SHM formats.
    pub modifier: Option<u64>,
    /// The modifier is `DRM_FORMAT_MOD_INVALID`.
    pub modifier_invalid: bool,
    /// Data type of the last buffer.
    pub data_type: Option<BufferDataType>,
    /// Path of the last buffer.
    pub path: Option<CapturePath>,
    /// Reason of the last path decision.
    pub reason: &'static str,
    /// Chunk size of the last buffer in bytes.
    pub buffer_size: u32,
    /// Frames sent to the consumer.
    pub frames: u64,
    /// Buffers dropped (skip, renegotiation, or a full channel).
    pub dropped: u64,
    /// The stream renegotiated to SHM formats.
    pub shm_renegotiated: bool,
}

impl Diagnostics {
    /// Sets the negotiated format values.
    pub fn set_format(
        &mut self,
        spa: Option<u32>,
        drm: Option<u32>,
        w: u32,
        h: u32,
        m: Option<u64>,
    ) {
        self.spa_format = spa;
        self.drm_fourcc = drm;
        self.width = w;
        self.height = h;
        self.modifier = m;
        self.modifier_invalid = m == Some(drm::MOD_INVALID);
    }

    /// Records one buffer decision. Returns `true` if the values that
    /// [`Diagnostics::summary`] prints changed, so the caller logs once on
    /// a change and not on each frame.
    pub fn record_buffer(
        &mut self,
        data_type: BufferDataType,
        decision: PathDecision,
        size: u32,
    ) -> bool {
        let changed = self.data_type != Some(data_type)
            || self.path != Some(decision.path)
            || self.reason != decision.reason
            || self.buffer_size != size;
        self.data_type = Some(data_type);
        self.path = Some(decision.path);
        self.reason = decision.reason;
        self.buffer_size = size;
        match decision.path {
            CapturePath::DmaBuf | CapturePath::Shm => {}
            CapturePath::Skip | CapturePath::RenegotiateShm | CapturePath::Fail => {
                self.dropped += 1
            }
        }
        changed
    }

    /// One-line summary for logs.
    pub fn summary(&self) -> String {
        let fourcc = self.drm_fourcc.map_or_else(|| "none".into(), fourcc_name);
        let modifier = match self.modifier {
            None => "none".to_string(),
            Some(m) if self.modifier_invalid => format!("{m:#x} (DRM_FORMAT_MOD_INVALID)"),
            Some(m) => format!("{m:#x}"),
        };
        format!(
            "backend={:?} format={} spa={:?} size={}x{} modifier={} data={:?} path={:?} ({}) buffer={}B frames={} dropped={} shm_renegotiated={}",
            self.backend,
            fourcc,
            self.spa_format,
            self.width,
            self.height,
            modifier,
            self.data_type,
            self.path,
            self.reason,
            self.buffer_size,
            self.frames,
            self.dropped,
            self.shm_renegotiated,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(data_type: BufferDataType) -> BufferInfo {
        BufferInfo {
            data_type,
            mapped: true,
            corrupted: false,
            chunk_size: 100,
        }
    }

    fn params(modifier: Option<u64>) -> NegotiatedParams {
        NegotiatedParams {
            modifier,
            ..Default::default()
        }
    }

    #[test]
    fn memfd_and_memptr_use_shm() {
        for t in [BufferDataType::MemFd, BufferDataType::MemPtr] {
            assert_eq!(select_path(&params(None), &buf(t)).path, CapturePath::Shm);
        }
    }

    #[test]
    fn unmapped_or_empty_shm_is_skipped() {
        let mut b = buf(BufferDataType::MemFd);
        b.mapped = false;
        assert_eq!(select_path(&params(None), &b).path, CapturePath::Skip);
        let mut b = buf(BufferDataType::MemPtr);
        b.chunk_size = 0;
        assert_eq!(select_path(&params(None), &b).path, CapturePath::Skip);
    }

    #[test]
    fn dmabuf_with_explicit_modifier_passes() {
        let d = select_path(&params(Some(drm::MOD_LINEAR)), &buf(BufferDataType::DmaBuf));
        assert_eq!(d.path, CapturePath::DmaBuf);
    }

    #[test]
    fn dmabuf_size_zero_still_passes() {
        let mut b = buf(BufferDataType::DmaBuf);
        b.chunk_size = 0;
        b.mapped = false;
        assert_eq!(
            select_path(&params(Some(0x0100_0000_0000_0001)), &b).path,
            CapturePath::DmaBuf
        );
    }

    #[test]
    fn mod_invalid_falls_back_to_shm() {
        let d = select_path(
            &params(Some(drm::MOD_INVALID)),
            &buf(BufferDataType::DmaBuf),
        );
        assert_eq!(d.path, CapturePath::RenegotiateShm);
        assert!(d.reason.contains("MOD_INVALID"));
    }

    #[test]
    fn dmabuf_without_modifier_falls_back_to_shm() {
        let d = select_path(&params(None), &buf(BufferDataType::DmaBuf));
        assert_eq!(d.path, CapturePath::RenegotiateShm);
    }

    #[test]
    fn import_failure_falls_back_to_shm() {
        let p = NegotiatedParams {
            modifier: Some(drm::MOD_LINEAR),
            dmabuf_import_failed: true,
            shm_renegotiated: false,
        };
        assert_eq!(
            select_path(&p, &buf(BufferDataType::DmaBuf)).path,
            CapturePath::RenegotiateShm
        );
    }

    fn renegotiated(modifier: Option<u64>, import_failed: bool) -> NegotiatedParams {
        NegotiatedParams {
            modifier,
            dmabuf_import_failed: import_failed,
            shm_renegotiated: true,
        }
    }

    #[test]
    fn no_second_renegotiation() {
        // Every unusable case, mapped and not mapped: never RenegotiateShm.
        for (m, failed) in [
            (Some(drm::MOD_INVALID), false),
            (Some(drm::MOD_INVALID), true),
            (None, false),
            (Some(drm::MOD_LINEAR), true),
            (Some(0x0100_0000_0000_0001), true),
        ] {
            for mapped in [true, false] {
                let mut b = buf(BufferDataType::DmaBuf);
                b.mapped = mapped;
                let d = select_path(&renegotiated(m, failed), &b);
                assert_ne!(d.path, CapturePath::RenegotiateShm, "{m:?} {failed}");
                assert_ne!(d.path, CapturePath::Skip, "{m:?} {failed}");
            }
        }
    }

    #[test]
    fn renegotiated_mapped_linear_dmabuf_is_copied() {
        let b = buf(BufferDataType::DmaBuf);
        for p in [
            renegotiated(Some(drm::MOD_INVALID), false),
            renegotiated(Some(drm::MOD_INVALID), true),
            renegotiated(Some(drm::MOD_LINEAR), true),
            renegotiated(None, false),
        ] {
            assert_eq!(select_path(&p, &b).path, CapturePath::Shm, "{p:?}");
        }
    }

    #[test]
    fn renegotiated_unusable_dmabuf_fails() {
        let mut b = buf(BufferDataType::DmaBuf);
        b.mapped = false;
        let d = select_path(&renegotiated(Some(drm::MOD_INVALID), false), &b);
        assert_eq!(d.path, CapturePath::Fail);
        assert!(d.reason.contains("not CPU-mappable"));
        // Mapped, but tiled and the import failed: a copy gives garbage.
        let d = select_path(
            &renegotiated(Some(0x0100_0000_0000_0001), true),
            &buf(BufferDataType::DmaBuf),
        );
        assert_eq!(d.path, CapturePath::Fail);
    }

    #[test]
    fn renegotiated_usable_dmabuf_passes() {
        let p = renegotiated(Some(0x0100_0000_0000_0001), false);
        assert_eq!(
            select_path(&p, &buf(BufferDataType::DmaBuf)).path,
            CapturePath::DmaBuf
        );
    }

    #[test]
    fn corrupted_and_unknown_are_skipped() {
        let mut b = buf(BufferDataType::DmaBuf);
        b.corrupted = true;
        assert_eq!(select_path(&params(Some(0)), &b).path, CapturePath::Skip);
        assert_eq!(
            select_path(&params(None), &buf(BufferDataType::Other(4))).path,
            CapturePath::Skip
        );
    }

    #[test]
    fn data_type_from_raw() {
        assert_eq!(BufferDataType::from_raw(1), BufferDataType::MemPtr);
        assert_eq!(BufferDataType::from_raw(2), BufferDataType::MemFd);
        assert_eq!(BufferDataType::from_raw(3), BufferDataType::DmaBuf);
        assert_eq!(BufferDataType::from_raw(0), BufferDataType::Other(0));
    }

    #[test]
    fn spa_mapping() {
        assert_eq!(spa_to_drm_fourcc(spa_format::BGRX), Some(drm::XRGB8888));
        assert_eq!(spa_to_drm_fourcc(spa_format::BGRA), Some(drm::ARGB8888));
        assert_eq!(spa_to_drm_fourcc(spa_format::NV12), Some(drm::NV12));
        assert_eq!(spa_to_drm_fourcc(0), None);
    }

    #[test]
    fn copy_range() {
        assert_eq!(shm_copy_range(0, 0, 16, 4, 64), Some(0..64));
        assert_eq!(shm_copy_range(8, 32, 16, 4, 64), Some(8..40));
        assert_eq!(shm_copy_range(8, 0, 16, 4, 64), None);
        assert_eq!(shm_copy_range(0, 0, 0, 4, 64), None);
        assert_eq!(shm_copy_range(0, 0, u32::MAX, u32::MAX, u32::MAX), None);
    }

    #[test]
    fn record_reports_change_once() {
        let mut d = Diagnostics::default();
        let dec = select_path(&params(None), &buf(BufferDataType::MemFd));
        assert!(d.record_buffer(BufferDataType::MemFd, dec, 100));
        assert!(!d.record_buffer(BufferDataType::MemFd, dec, 100));
        let dec = select_path(
            &params(Some(drm::MOD_INVALID)),
            &buf(BufferDataType::DmaBuf),
        );
        assert!(d.record_buffer(BufferDataType::DmaBuf, dec, 100));
        assert_eq!(d.dropped, 1);
    }

    #[test]
    fn summary_flags_mod_invalid() {
        let mut d = Diagnostics::default();
        d.set_format(
            Some(spa_format::BGRX),
            Some(drm::XRGB8888),
            1920,
            1080,
            Some(drm::MOD_INVALID),
        );
        assert!(d.modifier_invalid);
        let s = d.summary();
        assert!(s.contains("DRM_FORMAT_MOD_INVALID"));
        assert!(s.contains("XR24"));
        assert!(s.contains("1920x1080"));
    }
}
