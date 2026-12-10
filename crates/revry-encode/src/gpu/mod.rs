//! GPU import of DMA-BUF frames for the hardware encoders (zero-copy
//! capture).
//!
//! - NVIDIA ([`cuda`]): the DMA-BUF becomes an EGLImage on the EGL device
//!   of the GPU. A GL blit copies it into a GL texture that CUDA can map.
//!   One `cuMemcpy2D` copies the texture into an FFmpeg CUDA frame
//!   (`RGB0`). NVENC converts RGB to YUV itself.
//! - AMD and Intel ([`vaapi`]): the DMA-BUF becomes an FFmpeg DRM PRIME
//!   frame. A filter graph maps it to VA-API (`hwmap`) and converts it to
//!   NV12 (`scale_vaapi`). Not tested on hardware.
//!
//! Both importers load their libraries at run time (`dlopen` through
//! `libloading`, or FFmpeg), so the binary runs without them. If no
//! importer opens, the capture offers SHM only.
//!
//! The import is complete when [`Importer::import`] returns: the GPU has
//! read the DMA-BUF. The caller can then give the buffer back to the
//! producer.

mod cuda;
mod egl;
mod vaapi;

use std::ffi::CString;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};

use ffmpeg_next::ffi;
use ffmpeg_next::frame;
use revry_core::Vendor;

use crate::backend::Backend;

/// One plane of a DMA-BUF.
#[derive(Debug, Clone, Copy)]
pub struct DmaBufPlane<'a> {
    pub fd: BorrowedFd<'a>,
    /// Byte offset of the plane in its buffer.
    pub offset: u32,
    /// Bytes from the start of one row to the start of the next row.
    pub pitch: u32,
}

/// A DMA-BUF frame to import.
#[derive(Debug, Clone)]
pub struct DmaBuf<'a> {
    pub width: u32,
    pub height: u32,
    /// DRM fourcc code.
    pub fourcc: u32,
    /// DRM format modifier. All planes use the same modifier.
    pub modifier: u64,
    pub planes: Vec<DmaBufPlane<'a>>,
}

/// A hardware frame for the encoder (CUDA or VA-API). It holds a
/// reference to its hardware frames context.
pub struct GpuFrame {
    pub(crate) frame: frame::Video,
    pub(crate) backend: Backend,
    /// Presentation time in nanoseconds.
    pub pts_ns: i64,
}

impl GpuFrame {
    pub fn width(&self) -> u32 {
        self.frame.width()
    }

    pub fn height(&self) -> u32 {
        self.frame.height()
    }

    /// The encoder backend that takes this frame.
    pub fn backend(&self) -> Backend {
        self.backend
    }

    /// A new reference to the same hardware surface, with the time
    /// `pts_ns`. The encoder can take the surface again: a repeated frame
    /// costs no copy.
    pub fn new_ref(&self, pts_ns: i64) -> Result<GpuFrame, ImportError> {
        // SAFETY: `self.frame` owns a valid `AVFrame`. `av_frame_clone`
        // returns a new frame that refers to the same buffers, or null.
        let ptr = unsafe { ffi::av_frame_clone(self.frame.as_ptr()) };
        if ptr.is_null() {
            return err("av_frame_clone: out of memory");
        }
        Ok(GpuFrame {
            // SAFETY: `ptr` is a new frame that nothing else owns.
            frame: unsafe { frame::Video::wrap(ptr) },
            backend: self.backend,
            pts_ns,
        })
    }
}

impl std::fmt::Debug for GpuFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuFrame")
            .field("width", &self.width())
            .field("height", &self.height())
            .field("backend", &self.backend)
            .finish()
    }
}

/// An import or importer setup failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportError {
    pub msg: String,
    /// The GPU driver rejects this buffer (its modifier or layout). Other
    /// failures (memory, a CUDA error, a resize) are transient or belong
    /// to the importer, so the modifier stays.
    pub rejected: bool,
}

impl ImportError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            rejected: false,
        }
    }

    /// An error for a buffer that the driver or the plane list rejects.
    pub fn rejected(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            rejected: true,
        }
    }
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for ImportError {}

pub(crate) fn err<T>(msg: impl Into<String>) -> Result<T, ImportError> {
    Err(ImportError::new(msg))
}

/// Turns a negative FFmpeg return value into an error.
pub(crate) fn av_check(ret: i32, what: &str) -> Result<i32, ImportError> {
    if ret < 0 {
        err(format!("{what}: {}", ffmpeg_next::Error::from(ret)))
    } else {
        Ok(ret)
    }
}

/// An owned `AVBufferRef` (a device or frames context).
pub(crate) struct BufRef(*mut ffi::AVBufferRef);

impl BufRef {
    /// Takes ownership of `ptr`. Null gives `None`.
    ///
    /// # Safety
    /// `ptr` is null or a valid reference that nothing else unrefs.
    pub(crate) unsafe fn from_raw(ptr: *mut ffi::AVBufferRef) -> Option<Self> {
        (!ptr.is_null()).then_some(Self(ptr))
    }

    pub(crate) fn as_ptr(&self) -> *mut ffi::AVBufferRef {
        self.0
    }

    /// Gives up ownership of the reference.
    pub(crate) fn into_raw(self) -> *mut ffi::AVBufferRef {
        let p = self.0;
        std::mem::forget(self);
        p
    }

    /// A new reference to the same buffer.
    pub(crate) fn new_ref(&self) -> Result<Self, ImportError> {
        // SAFETY: `self.0` is a valid reference. `av_buffer_ref` returns a
        // new reference or null.
        unsafe { Self::from_raw(ffi::av_buffer_ref(self.0)) }
            .ok_or_else(|| ImportError::new("av_buffer_ref: out of memory"))
    }
}

impl Drop for BufRef {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a reference that this value owns.
        unsafe { ffi::av_buffer_unref(&mut self.0) };
    }
}

// SAFETY: FFmpeg buffer references count with atomics. A device or frames
// context has no thread affinity; the owner uses it from one thread at a
// time.
unsafe impl Send for BufRef {}

/// Creates an FFmpeg hardware device context.
pub(crate) fn hw_device(
    kind: ffi::AVHWDeviceType,
    device: Option<&str>,
) -> Result<BufRef, ImportError> {
    let dev = device
        .map(CString::new)
        .transpose()
        .map_err(|_| ImportError::new("device name has a NUL byte"))?;
    let mut out = std::ptr::null_mut();
    // SAFETY: `out` is a valid out pointer. `dev` lives during the call.
    let ret = unsafe {
        ffi::av_hwdevice_ctx_create(
            &mut out,
            kind,
            dev.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
            std::ptr::null_mut(),
            0,
        )
    };
    av_check(ret, &format!("av_hwdevice_ctx_create {kind:?}"))?;
    // SAFETY: on success `out` is a new reference that we own.
    unsafe { BufRef::from_raw(out) }.ok_or_else(|| ImportError::new("no device context"))
}

/// Creates a hardware frames context of `format` frames with `sw_format`
/// data on `device`. `pool` 0 gives a dynamic pool.
pub(crate) fn hw_frames(
    device: &BufRef,
    format: ffi::AVPixelFormat,
    sw_format: ffi::AVPixelFormat,
    width: u32,
    height: u32,
    pool: i32,
) -> Result<BufRef, ImportError> {
    // SAFETY: `device` is a valid device reference. The new frames
    // reference is owned by `frames`, and `data` points to its
    // `AVHWFramesContext` until init.
    unsafe {
        let frames = BufRef::from_raw(ffi::av_hwframe_ctx_alloc(device.as_ptr()))
            .ok_or_else(|| ImportError::new("av_hwframe_ctx_alloc failed"))?;
        let ctx = (*frames.as_ptr()).data.cast::<ffi::AVHWFramesContext>();
        (*ctx).format = format;
        (*ctx).sw_format = sw_format;
        (*ctx).width = width as i32;
        (*ctx).height = height as i32;
        (*ctx).initial_pool_size = pool;
        av_check(
            ffi::av_hwframe_ctx_init(frames.as_ptr()),
            "av_hwframe_ctx_init",
        )?;
        Ok(frames)
    }
}

/// Gets an empty hardware frame from `frames`.
pub(crate) fn hw_frame(frames: &BufRef) -> Result<frame::Video, ImportError> {
    let mut out = frame::Video::empty();
    // SAFETY: `out` owns a valid empty `AVFrame`. `frames` is a valid
    // initialized frames context.
    let ret = unsafe { ffi::av_hwframe_get_buffer(frames.as_ptr(), out.as_mut_ptr(), 0) };
    av_check(ret, "av_hwframe_get_buffer")?;
    Ok(out)
}

/// A new reference to the hardware frames context of `f`.
pub(crate) fn frames_of(f: &frame::Video) -> Option<BufRef> {
    // SAFETY: `f` owns a valid `AVFrame`. A non-null `hw_frames_ctx` is a
    // valid reference; `av_buffer_ref` makes a new one.
    unsafe {
        let ctx = (*f.as_ptr()).hw_frames_ctx;
        if ctx.is_null() {
            None
        } else {
            BufRef::from_raw(ffi::av_buffer_ref(ctx))
        }
    }
}

/// A VA-API frames context (NV12) on the render node of `vendor`, for the
/// upload of CPU frames.
pub(crate) fn vaapi_upload_frames(
    vendor: Vendor,
    width: u32,
    height: u32,
) -> Result<BufRef, ImportError> {
    let node = vaapi_render_node(vaapi_vendor_ids(vendor), None)
        .ok_or_else(|| ImportError::new(format!("no {vendor:?} render node")))?;
    let device = hw_device(
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        Some(&node.to_string_lossy()),
    )?;
    hw_frames(
        &device,
        ffi::AVPixelFormat::AV_PIX_FMT_VAAPI,
        ffi::AVPixelFormat::AV_PIX_FMT_NV12,
        width,
        height,
        0,
    )
}

/// Copies the CPU frame `sw` into a new hardware frame from `frames`.
pub(crate) fn upload(frames: &BufRef, sw: &frame::Video) -> Result<frame::Video, ImportError> {
    let mut hw = hw_frame(frames)?;
    // SAFETY: both frames are valid; `hw` has buffers of the frames
    // context, whose software format is the format of `sw`.
    let ret = unsafe { ffi::av_hwframe_transfer_data(hw.as_mut_ptr(), sw.as_ptr(), 0) };
    av_check(ret, "av_hwframe_transfer_data")?;
    Ok(hw)
}

/// FFmpeg software format of a packed RGB DRM fourcc.
pub(crate) fn sw_format(fourcc: u32) -> Option<ffi::AVPixelFormat> {
    use ffi::AVPixelFormat as P;
    // DRM names give the order of a little-endian word; FFmpeg names give
    // the memory byte order.
    Some(match &fourcc.to_le_bytes() {
        b"XR24" => P::AV_PIX_FMT_BGR0,
        b"AR24" => P::AV_PIX_FMT_BGRA,
        b"XB24" => P::AV_PIX_FMT_RGB0,
        b"AB24" => P::AV_PIX_FMT_RGBA,
        _ => return None,
    })
}

/// PCI vendor IDs.
#[cfg(test)]
const PCI_NVIDIA: u16 = 0x10de;
const PCI_AMD: u16 = 0x1002;
const PCI_INTEL: u16 = 0x8086;

/// A DRM render node of the system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderNode {
    /// `/dev/dri/renderD*`.
    pub(crate) path: PathBuf,
    /// PCI vendor ID.
    pub(crate) vendor: u16,
    /// Resolved sysfs path of the PCI device. Two nodes with the same
    /// path belong to one GPU.
    pub(crate) device: PathBuf,
}

/// Render nodes and their PCI vendor, from `sys` (`/sys/class/drm`),
/// sorted by path.
pub(crate) fn render_nodes(sys: &Path) -> Vec<RenderNode> {
    let mut out: Vec<RenderNode> = std::fs::read_dir(sys)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if !name.starts_with("renderD") {
                return None;
            }
            let dev = e.path().join("device");
            let vendor = std::fs::read_to_string(dev.join("vendor")).ok()?;
            let vendor = u16::from_str_radix(vendor.trim().trim_start_matches("0x"), 16).ok()?;
            Some(RenderNode {
                path: Path::new("/dev/dri").join(name),
                vendor,
                device: std::fs::canonicalize(&dev).unwrap_or(dev),
            })
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// The sysfs PCI device of a DRM device number (a card or a render node),
/// for example from the main device of the DMA-BUF feedback.
fn device_of(dev: u64) -> Option<PathBuf> {
    let (major, minor) = (libc::major(dev), libc::minor(dev));
    std::fs::canonicalize(format!("/sys/dev/char/{major}:{minor}/device")).ok()
}

/// The render node on the GPU `device` when it is one of `vendors`, else
/// the first render node of a vendor in `vendors`.
pub(crate) fn pick_render_node(
    nodes: &[RenderNode],
    vendors: &[u16],
    device: Option<&Path>,
) -> Option<PathBuf> {
    let mut of_vendor = nodes.iter().filter(|n| vendors.contains(&n.vendor));
    of_vendor
        .clone()
        .find(|n| device.is_some_and(|d| n.device == d))
        .or_else(|| of_vendor.next())
        .map(|n| n.path.clone())
}

/// The VA-API render node of a vendor. `dev` is the number of the DRM
/// device of the DMA-BUFs, when known.
fn vaapi_render_node(vendors: &[u16], dev: Option<u64>) -> Option<PathBuf> {
    pick_render_node(
        &render_nodes(Path::new("/sys/class/drm")),
        vendors,
        dev.and_then(device_of).as_deref(),
    )
}

/// The PCI vendor IDs of the VA-API GPUs of a vendor.
fn vaapi_vendor_ids(vendor: Vendor) -> &'static [u16] {
    match vendor {
        Vendor::Amd => &[PCI_AMD],
        Vendor::Intel => &[PCI_INTEL],
        Vendor::Nvidia => &[],
    }
}

enum ImporterInner {
    Cuda(Box<cuda::CudaImporter>),
    Vaapi(Box<vaapi::VaapiImporter>),
}

/// Imports DMA-BUF frames into hardware frames for one encoder backend.
pub struct Importer {
    inner: ImporterInner,
    /// Optional `(max_w, max_h)` cap applied on the GPU during import.
    max_resolution: Option<(u32, u32)>,
}

impl Importer {
    /// Opens the importer for a GPU vendor: CUDA for NVIDIA, VA-API for AMD
    /// and Intel. Fails when the libraries or the device are missing.
    pub fn open(vendor: Vendor) -> Result<Self, ImportError> {
        Self::open_on(vendor, None)
    }

    /// Like `open`. For AMD and Intel, `device` is the number (`dev_t`) of
    /// the DRM device that makes the DMA-BUFs, when the capture knows it.
    /// The importer then uses the render node of that GPU. Without it, the
    /// importer uses the first render node of the vendor.
    pub fn open_on(vendor: Vendor, device: Option<u64>) -> Result<Self, ImportError> {
        crate::init().map_err(|e| ImportError::new(e.to_string()))?;
        let inner = match vendor {
            Vendor::Nvidia => ImporterInner::Cuda(Box::new(cuda::CudaImporter::open()?)),
            Vendor::Amd | Vendor::Intel => {
                let node = vaapi_render_node(vaapi_vendor_ids(vendor), device)
                    .ok_or_else(|| ImportError::new(format!("no {vendor:?} render node")))?;
                ImporterInner::Vaapi(Box::new(vaapi::VaapiImporter::open(&node)?))
            }
        };
        Ok(Self {
            inner,
            max_resolution: None,
        })
    }

    /// Sets the maximum output `(width, height)` for imported GPU frames.
    /// Frames larger than the cap are downscaled on the GPU keeping aspect
    /// ratio and even dimensions.
    pub fn set_max_resolution(&mut self, max: Option<(u32, u32)>) {
        self.max_resolution = max;
    }

    /// The encoder backend of the frames.
    pub fn backend(&self) -> Backend {
        match &self.inner {
            ImporterInner::Cuda(_) => Backend::Nvenc,
            ImporterInner::Vaapi(_) => Backend::Vaapi,
        }
    }

    /// The modifiers that the importer can import for a DRM fourcc, best
    /// first. Empty when the format is not supported.
    pub fn modifiers(&self, fourcc: u32) -> Vec<u64> {
        if sw_format(fourcc).is_none() {
            return Vec::new();
        }
        match &self.inner {
            ImporterInner::Cuda(i) => i.modifiers(fourcc),
            ImporterInner::Vaapi(i) => i.modifiers(fourcc),
        }
    }

    /// Imports one frame. On return the GPU has read the DMA-BUF.
    pub fn import(&mut self, buf: &DmaBuf<'_>, pts_ns: i64) -> Result<GpuFrame, ImportError> {
        if buf.planes.is_empty() || buf.planes.len() > 4 {
            return Err(ImportError::rejected(format!(
                "{} planes",
                buf.planes.len()
            )));
        }
        if buf.width == 0 || buf.height == 0 {
            return Err(ImportError::rejected("zero size"));
        }
        #[cfg(feature = "test-reject")]
        if let Ok(v) = std::env::var("REVRY_TEST_REJECT_MODIFIER")
            && u64::from_str_radix(v.trim_start_matches("0x"), 16) == Ok(buf.modifier)
        {
            return Err(ImportError::rejected("forced rejection (test build)"));
        }
        let (out_w, out_h) = match self.max_resolution {
            Some((mw, mh)) => revry_core::cap_resolution(buf.width, buf.height, mw, mh),
            None => (buf.width, buf.height),
        };
        let frame = match &mut self.inner {
            ImporterInner::Cuda(i) => i.import(buf, out_w, out_h)?,
            ImporterInner::Vaapi(i) => i.import(buf, out_w, out_h)?,
        };
        Ok(GpuFrame {
            frame,
            backend: self.backend(),
            pts_ns,
        })
    }
}

impl std::fmt::Debug for Importer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Importer({:?})", self.backend())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, vendor: u16, device: &str) -> RenderNode {
        RenderNode {
            path: PathBuf::from("/dev/dri").join(name),
            vendor,
            device: PathBuf::from(device),
        }
    }

    #[test]
    fn render_node_pick() {
        let nodes = vec![
            node("renderD128", PCI_NVIDIA, "/pci/0"),
            node("renderD129", PCI_AMD, "/pci/1"),
            node("renderD130", PCI_INTEL, "/pci/2"),
            node("renderD131", PCI_AMD, "/pci/3"),
        ];
        let both = [PCI_AMD, PCI_INTEL];
        let pick = |v: &[u16], d: Option<&str>| pick_render_node(&nodes, v, d.map(Path::new));
        // No device: the first node of the vendor.
        assert_eq!(
            pick(&[PCI_AMD], None),
            Some(PathBuf::from("/dev/dri/renderD129"))
        );
        assert_eq!(
            pick(&[PCI_INTEL], None),
            Some(PathBuf::from("/dev/dri/renderD130"))
        );
        // The device of the DMA-BUFs wins.
        assert_eq!(
            pick(&[PCI_AMD], Some("/pci/3")),
            Some(PathBuf::from("/dev/dri/renderD131"))
        );
        assert_eq!(
            pick(&both, Some("/pci/2")),
            Some(PathBuf::from("/dev/dri/renderD130"))
        );
        // A device of another vendor, or an unknown one, does not count.
        assert_eq!(
            pick(&[PCI_AMD], Some("/pci/2")),
            Some(PathBuf::from("/dev/dri/renderD129"))
        );
        assert_eq!(
            pick(&[PCI_AMD], Some("/pci/9")),
            Some(PathBuf::from("/dev/dri/renderD129"))
        );
        assert_eq!(pick(&[], None), None);
        assert_eq!(pick_render_node(&nodes[..1], &both, None), None);
    }

    #[test]
    fn render_nodes_read_sysfs() {
        let dir = tempfile::tempdir().unwrap();
        for (name, vendor) in [("renderD129", "0x8086\n"), ("card0", "0x10de\n")] {
            let dev = dir.path().join(name).join("device");
            std::fs::create_dir_all(&dev).unwrap();
            std::fs::write(dev.join("vendor"), vendor).unwrap();
        }
        let nodes = render_nodes(dir.path());
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].path, PathBuf::from("/dev/dri/renderD129"));
        assert_eq!(nodes[0].vendor, PCI_INTEL);
        assert_eq!(
            nodes[0].device,
            std::fs::canonicalize(dir.path().join("renderD129/device")).unwrap()
        );
    }

    #[test]
    fn sw_formats_follow_memory_order() {
        use ffi::AVPixelFormat as P;
        let fourcc = |s: &[u8; 4]| u32::from_le_bytes(*s);
        assert_eq!(sw_format(fourcc(b"XR24")), Some(P::AV_PIX_FMT_BGR0));
        assert_eq!(sw_format(fourcc(b"XB24")), Some(P::AV_PIX_FMT_RGB0));
        assert_eq!(sw_format(fourcc(b"NV12")), None);
    }
}
