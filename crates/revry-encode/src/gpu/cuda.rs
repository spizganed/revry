//! NVIDIA importer: DMA-BUF -> EGLImage -> GL texture -> CUDA frame.
//!
//! The CUDA context is the one of the FFmpeg CUDA device, so NVENC uses the
//! frames with no copy. `libcuda.so.1` loads at run time.
//!
//! All unsafe CUDA calls of the importer are in this module.

use std::ffi::c_void;

use ffmpeg_next::ffi;
use ffmpeg_next::frame;
use libloading::Library;

use super::egl::{DeviceMatch, Display, Gl};
use super::{BufRef, DmaBuf, ImportError, err, hw_device, hw_frame, hw_frames};

type CUresult = i32;
type CUcontext = *mut c_void;
type CUgraphicsResource = *mut c_void;
type CUarray = *mut c_void;

const GL_TEXTURE_2D: u32 = 0x0DE1;
const CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY: u32 = 1;
const CU_MEMORYTYPE_DEVICE: u32 = 2;
const CU_MEMORYTYPE_ARRAY: u32 = 3;

/// `CUDA_MEMCPY2D` (v2) from `cuda.h`.
#[repr(C)]
struct Memcpy2D {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: u32,
    src_host: *const c_void,
    src_device: u64,
    src_array: CUarray,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: u32,
    dst_host: *mut c_void,
    dst_device: u64,
    dst_array: CUarray,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

/// CUDA driver functions.
struct Cuda {
    _lib: Library,
    ctx_push: unsafe extern "C" fn(CUcontext) -> CUresult,
    ctx_pop: unsafe extern "C" fn(*mut CUcontext) -> CUresult,
    ctx_synchronize: unsafe extern "C" fn() -> CUresult,
    gl_register_image: unsafe extern "C" fn(*mut CUgraphicsResource, u32, u32, u32) -> CUresult,
    unregister: unsafe extern "C" fn(CUgraphicsResource) -> CUresult,
    map: unsafe extern "C" fn(u32, *mut CUgraphicsResource, *mut c_void) -> CUresult,
    unmap: unsafe extern "C" fn(u32, *mut CUgraphicsResource, *mut c_void) -> CUresult,
    mapped_array: unsafe extern "C" fn(*mut CUarray, CUgraphicsResource, u32, u32) -> CUresult,
    memcpy_2d: unsafe extern "C" fn(*const Memcpy2D) -> CUresult,
}

macro_rules! sym {
    ($lib:expr, $name:literal) => {
        // SAFETY: the symbol has the C type of the field that receives it
        // (from `cuda.h`). The library stays loaded in `Cuda`.
        *unsafe { $lib.get(concat!($name, "\0").as_bytes()) }
            .map_err(|e| ImportError::new(format!("{}: {e}", $name)))?
    };
}

impl Cuda {
    fn load() -> Result<Self, ImportError> {
        // SAFETY: libcuda runs no init code that depends on us. FFmpeg
        // loads the same library, so both share one driver instance.
        let lib = unsafe { Library::new("libcuda.so.1") }
            .map_err(|e| ImportError::new(format!("libcuda.so.1: {e}")))?;
        Ok(Self {
            ctx_push: sym!(lib, "cuCtxPushCurrent_v2"),
            ctx_pop: sym!(lib, "cuCtxPopCurrent_v2"),
            ctx_synchronize: sym!(lib, "cuCtxSynchronize"),
            gl_register_image: sym!(lib, "cuGraphicsGLRegisterImage"),
            unregister: sym!(lib, "cuGraphicsUnregisterResource"),
            map: sym!(lib, "cuGraphicsMapResources"),
            unmap: sym!(lib, "cuGraphicsUnmapResources"),
            mapped_array: sym!(lib, "cuGraphicsSubResourceGetMappedArray"),
            memcpy_2d: sym!(lib, "cuMemcpy2D_v2"),
            _lib: lib,
        })
    }
}

fn check(r: CUresult, what: &str) -> Result<(), ImportError> {
    if r == 0 {
        Ok(())
    } else {
        err(format!("{what}: CUDA error {r}"))
    }
}

/// The NVIDIA importer.
pub struct CudaImporter {
    cuda: Cuda,
    /// The target texture registered with CUDA. Null before the first
    /// frame.
    resource: CUgraphicsResource,
    gl: Gl,
    device: BufRef,
    cuda_ctx: CUcontext,
    /// CUDA frames context (`RGB0`) for the current size.
    frames: Option<(BufRef, u32, u32)>,
}

// SAFETY: the GL context is made current and the CUDA context is pushed on
// the calling thread in each call. The owner uses the importer from one
// thread at a time (`&mut self`).
unsafe impl Send for CudaImporter {}

impl CudaImporter {
    pub(super) fn open() -> Result<Self, ImportError> {
        let cuda = Cuda::load()?;
        let display = Display::open(DeviceMatch::Cuda)?;
        let ordinal = display
            .cuda_device
            .ok_or_else(|| ImportError::new("EGL device has no CUDA device"))?;
        let device = hw_device(
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            Some(&ordinal.to_string()),
        )?;
        // SAFETY: a CUDA device context has an `AVCUDADeviceContext` as its
        // `hwctx`.
        let cuda_ctx = unsafe {
            let dev = (*device.as_ptr()).data.cast::<ffi::AVHWDeviceContext>();
            (*(*dev).hwctx.cast::<ffi::AVCUDADeviceContext>())
                .cuda_ctx
                .cast()
        };
        let gl = Gl::new(display)?;
        Ok(Self {
            cuda,
            resource: std::ptr::null_mut(),
            gl,
            device,
            cuda_ctx,
            frames: None,
        })
    }

    pub(super) fn modifiers(&self, fourcc: u32) -> Vec<u64> {
        self.gl.display().modifiers(fourcc)
    }

    /// Unregisters the target texture from CUDA. It is not mapped here.
    fn unregister(&mut self) -> Result<(), ImportError> {
        if self.resource.is_null() {
            return Ok(());
        }
        let _gl = self.gl.current()?;
        with_cuda_ctx(&self.cuda, self.cuda_ctx, || {
            // SAFETY: the resource is registered and not mapped.
            unsafe { (self.cuda.unregister)(self.resource) };
            self.resource = std::ptr::null_mut();
            Ok(())
        })
    }

    pub(super) fn import(
        &mut self,
        buf: &DmaBuf<'_>,
        out_w: u32,
        out_h: u32,
    ) -> Result<frame::Video, ImportError> {
        let (w, h) = (out_w, out_h);
        if self.gl.size() != (w, h) {
            // The texture is about to be deleted. CUDA must drop its
            // registration first.
            self.unregister()?;
        }
        if !matches!(&self.frames, Some((_, fw, fh)) if (*fw, *fh) == (w, h)) {
            let frames = hw_frames(
                &self.device,
                ffi::AVPixelFormat::AV_PIX_FMT_CUDA,
                // A GL RGBA8 texture has the bytes R, G, B, A in memory.
                ffi::AVPixelFormat::AV_PIX_FMT_RGB0,
                w,
                h,
                0,
            )?;
            self.frames = Some((frames, w, h));
        }
        let mut out = hw_frame(&self.frames.as_ref().expect("frames are set").0)?;
        // CUDA maps a GL resource only while its GL context is current, so
        // the guard lives until the unmap.
        let mut gl = self.gl.current()?;
        let (texture, new) = gl.target(w, h)?;
        if new || self.resource.is_null() {
            with_cuda_ctx(&self.cuda, self.cuda_ctx, || {
                // SAFETY: the GL context is current (`gl`), and
                // `texture` is a complete RGBA8 2D texture.
                check(
                    unsafe {
                        (self.cuda.gl_register_image)(
                            &mut self.resource,
                            texture,
                            GL_TEXTURE_2D,
                            CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY,
                        )
                    },
                    "cuGraphicsGLRegisterImage",
                )
            })?;
        }
        gl.blit(buf)?;
        with_cuda_ctx(&self.cuda, self.cuda_ctx, || {
            // SAFETY: the resource is registered with the current context.
            // Map waits for the GL blit. The array is valid until unmap.
            // `out` is a CUDA frame of size w x h: `data[0]` is a device
            // pointer with pitch `linesize[0]`.
            unsafe {
                check(
                    (self.cuda.map)(1, &mut self.resource, std::ptr::null_mut()),
                    "cuGraphicsMapResources",
                )?;
                let mut array = std::ptr::null_mut();
                let mut r = (self.cuda.mapped_array)(&mut array, self.resource, 0, 0);
                if r == 0 {
                    let f = out.as_mut_ptr();
                    let copy = Memcpy2D {
                        src_x_in_bytes: 0,
                        src_y: 0,
                        src_memory_type: CU_MEMORYTYPE_ARRAY,
                        src_host: std::ptr::null(),
                        src_device: 0,
                        src_array: array,
                        src_pitch: 0,
                        dst_x_in_bytes: 0,
                        dst_y: 0,
                        dst_memory_type: CU_MEMORYTYPE_DEVICE,
                        dst_host: std::ptr::null_mut(),
                        dst_device: (*f).data[0] as u64,
                        dst_array: std::ptr::null_mut(),
                        dst_pitch: (*f).linesize[0] as usize,
                        width_in_bytes: w as usize * 4,
                        height: h as usize,
                    };
                    r = (self.cuda.memcpy_2d)(&copy);
                    // The DMA-BUF must not be in use when the caller gives
                    // it back to the producer. The copy reads the target,
                    // which the blit wrote, so its end means both are done.
                    if r == 0 {
                        r = (self.cuda.ctx_synchronize)();
                    }
                }
                (self.cuda.unmap)(1, &mut self.resource, std::ptr::null_mut());
                check(r, "CUDA copy")
            }
        })?;
        drop(gl);
        Ok(out)
    }
}

/// Runs `f` with `cuda_ctx` current on this thread.
fn with_cuda_ctx<T>(
    cuda: &Cuda,
    cuda_ctx: *mut c_void,
    f: impl FnOnce() -> Result<T, ImportError>,
) -> Result<T, ImportError> {
    // SAFETY: `cuda_ctx` lives as long as the owning device context.
    check(unsafe { (cuda.ctx_push)(cuda_ctx) }, "cuCtxPushCurrent")?;
    let r = f();
    let mut old = std::ptr::null_mut();
    // SAFETY: pops the context that the push above made current.
    unsafe { (cuda.ctx_pop)(&mut old) };
    r
}

impl Drop for CudaImporter {
    fn drop(&mut self) {
        let _ = self.unregister();
    }
}
