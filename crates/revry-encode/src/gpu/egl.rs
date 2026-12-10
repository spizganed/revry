//! EGL and GL through `dlopen`: the EGL device of a GPU, the DMA-BUF
//! modifier query, the DMA-BUF import as an EGLImage, and a GL blit of
//! that image into a texture that CUDA can map.
//!
//! All unsafe EGL and GL calls of the importers are in this module.

// The `load!(proc ..)` macro casts a proc address to the type of the field
// that receives it. The field has the type, so a turbofish adds nothing.
#![allow(clippy::missing_transmute_annotations)]

use std::ffi::{CStr, c_char, c_void};
use std::path::Path;

use libloading::Library;

use super::{DmaBuf, ImportError, err};

type EGLDisplay = *mut c_void;
type EGLDeviceEXT = *mut c_void;
type EGLContext = *mut c_void;
type EGLImage = *mut c_void;
type EGLint = i32;
type EGLBoolean = u32;
type EGLenum = u32;
type EGLAttrib = isize;

const EGL_NONE: EGLint = 0x3038;
const EGL_EXTENSIONS: EGLint = 0x3055;
const EGL_OPENGL_API: EGLenum = 0x30A2;
const EGL_PLATFORM_DEVICE_EXT: EGLenum = 0x313F;
const EGL_CUDA_DEVICE_NV: EGLint = 0x323A;
const EGL_DRM_RENDER_NODE_FILE_EXT: EGLint = 0x3377;
const EGL_LINUX_DMA_BUF_EXT: EGLenum = 0x3270;
const EGL_WIDTH: EGLAttrib = 0x3057;
const EGL_HEIGHT: EGLAttrib = 0x3056;
const EGL_LINUX_DRM_FOURCC_EXT: EGLAttrib = 0x3271;
const EGL_IMAGE_PRESERVED_KHR: EGLAttrib = 0x30D2;
/// FD, OFFSET, PITCH, MODIFIER_LO, MODIFIER_HI for planes 0 to 3.
const PLANE_ATTRIBS: [[EGLAttrib; 5]; 4] = [
    [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
    [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
    [0x3278, 0x3279, 0x327A, 0x3447, 0x3448],
    [0x3440, 0x3441, 0x3442, 0x3449, 0x344A],
];

const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_NEAREST: i32 = 0x2600;
const GL_LINEAR: i32 = 0x2601;
const GL_RGBA8: i32 = 0x8058;
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: u32 = 0x8CA9;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;

/// Copies a function pointer out of `lib`, or out of `eglGetProcAddress`.
macro_rules! load {
    ($lib:expr, $name:literal) => {
        // SAFETY: the symbol has the C type of the field that receives it
        // (from the EGL headers). The library stays loaded in `Egl`.
        *unsafe { $lib.get(concat!($name, "\0").as_bytes()) }
            .map_err(|e| ImportError::new(format!("{}: {e}", $name)))?
    };
    (proc $gpa:expr, $name:literal) => {{
        // SAFETY: `eglGetProcAddress` takes a NUL-terminated name.
        let p = unsafe { $gpa(concat!($name, "\0").as_ptr().cast()) };
        if p.is_null() {
            return err(concat!("no ", $name));
        }
        // SAFETY: a non-null result is the function with the C type of the
        // field that receives it.
        unsafe { std::mem::transmute::<*mut c_void, _>(p) }
    }};
}

/// EGL functions.
struct Egl {
    _lib: Library,
    get_error: unsafe extern "C" fn() -> EGLint,
    initialize: unsafe extern "C" fn(EGLDisplay, *mut EGLint, *mut EGLint) -> EGLBoolean,
    terminate: unsafe extern "C" fn(EGLDisplay) -> EGLBoolean,
    query_string: unsafe extern "C" fn(EGLDisplay, EGLint) -> *const c_char,
    bind_api: unsafe extern "C" fn(EGLenum) -> EGLBoolean,
    create_context:
        unsafe extern "C" fn(EGLDisplay, *mut c_void, EGLContext, *const EGLint) -> EGLContext,
    destroy_context: unsafe extern "C" fn(EGLDisplay, EGLContext) -> EGLBoolean,
    make_current:
        unsafe extern "C" fn(EGLDisplay, *mut c_void, *mut c_void, EGLContext) -> EGLBoolean,
    create_image: unsafe extern "C" fn(
        EGLDisplay,
        EGLContext,
        EGLenum,
        *mut c_void,
        *const EGLAttrib,
    ) -> EGLImage,
    destroy_image: unsafe extern "C" fn(EGLDisplay, EGLImage) -> EGLBoolean,
    get_proc_address: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    query_devices: unsafe extern "C" fn(EGLint, *mut EGLDeviceEXT, *mut EGLint) -> EGLBoolean,
    query_device_string: unsafe extern "C" fn(EGLDeviceEXT, EGLint) -> *const c_char,
    query_device_attrib: unsafe extern "C" fn(EGLDeviceEXT, EGLint, *mut EGLAttrib) -> EGLBoolean,
    get_platform_display: unsafe extern "C" fn(EGLenum, *mut c_void, *const EGLint) -> EGLDisplay,
    query_modifiers: unsafe extern "C" fn(
        EGLDisplay,
        EGLint,
        EGLint,
        *mut u64,
        *mut EGLBoolean,
        *mut EGLint,
    ) -> EGLBoolean,
}

impl Egl {
    fn load() -> Result<Self, ImportError> {
        // SAFETY: libEGL runs no unsafe init code that depends on us.
        let lib = unsafe { Library::new("libEGL.so.1") }
            .map_err(|e| ImportError::new(format!("libEGL.so.1: {e}")))?;
        let gpa: unsafe extern "C" fn(*const c_char) -> *mut c_void =
            load!(lib, "eglGetProcAddress");
        Ok(Self {
            get_error: load!(lib, "eglGetError"),
            initialize: load!(lib, "eglInitialize"),
            terminate: load!(lib, "eglTerminate"),
            query_string: load!(lib, "eglQueryString"),
            bind_api: load!(lib, "eglBindAPI"),
            create_context: load!(lib, "eglCreateContext"),
            destroy_context: load!(lib, "eglDestroyContext"),
            make_current: load!(lib, "eglMakeCurrent"),
            create_image: load!(lib, "eglCreateImage"),
            destroy_image: load!(lib, "eglDestroyImage"),
            get_proc_address: gpa,
            query_devices: load!(proc gpa, "eglQueryDevicesEXT"),
            query_device_string: load!(proc gpa, "eglQueryDeviceStringEXT"),
            query_device_attrib: load!(proc gpa, "eglQueryDeviceAttribEXT"),
            get_platform_display: load!(proc gpa, "eglGetPlatformDisplayEXT"),
            query_modifiers: load!(proc gpa, "eglQueryDmaBufModifiersEXT"),
            _lib: lib,
        })
    }

    fn error(&self, what: &str) -> ImportError {
        // SAFETY: eglGetError has no preconditions.
        ImportError::new(format!("{what}: EGL error {:#x}", unsafe {
            (self.get_error)()
        }))
    }
}

/// Reads a C string that EGL owns. Null gives "".
fn egl_str(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: EGL returns NUL-terminated static strings.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// Which EGL device to open.
pub(super) enum DeviceMatch<'a> {
    /// The first NVIDIA device (`EGL_NV_device_cuda`).
    Cuda,
    /// The device of this render node.
    RenderNode(&'a Path),
}

/// An initialized EGL display on one GPU device.
pub(super) struct Display {
    egl: Egl,
    dpy: EGLDisplay,
    /// CUDA device ordinal of the display (NVIDIA only).
    pub(super) cuda_device: Option<i32>,
}

// SAFETY: an EGL display handle has no thread affinity. The owner uses it
// from one thread at a time.
unsafe impl Send for Display {}

impl Display {
    pub(super) fn open(which: DeviceMatch<'_>) -> Result<Self, ImportError> {
        let egl = Egl::load()?;
        let mut devices = [std::ptr::null_mut(); 16];
        let mut n = 0;
        // SAFETY: the array has room for 16 devices; `n` is a valid out
        // pointer.
        if unsafe { (egl.query_devices)(16, devices.as_mut_ptr(), &mut n) } == 0 {
            return Err(egl.error("eglQueryDevicesEXT"));
        }
        let mut found = None;
        for &dev in &devices[..n.clamp(0, 16) as usize] {
            // SAFETY: `dev` comes from eglQueryDevicesEXT.
            let exts = egl_str(unsafe { (egl.query_device_string)(dev, EGL_EXTENSIONS) });
            let ok = match &which {
                DeviceMatch::Cuda => exts.contains("EGL_NV_device_cuda"),
                DeviceMatch::RenderNode(node) => {
                    exts.contains("EGL_EXT_device_drm_render_node")
                        && egl_str(unsafe {
                            // SAFETY: as above.
                            (egl.query_device_string)(dev, EGL_DRM_RENDER_NODE_FILE_EXT)
                        }) == node.to_string_lossy()
                }
            };
            if ok {
                found = Some(dev);
                break;
            }
        }
        let dev = found.ok_or_else(|| ImportError::new("no matching EGL device"))?;
        let cuda_device = match which {
            DeviceMatch::Cuda => {
                let mut v: EGLAttrib = 0;
                // SAFETY: `dev` is a valid device; `v` is a valid out pointer.
                (unsafe { (egl.query_device_attrib)(dev, EGL_CUDA_DEVICE_NV, &mut v) } != 0)
                    .then_some(v as i32)
            }
            DeviceMatch::RenderNode(_) => None,
        };
        // SAFETY: `dev` is a valid device for EGL_PLATFORM_DEVICE_EXT. The
        // attribute list is empty (null).
        let dpy =
            unsafe { (egl.get_platform_display)(EGL_PLATFORM_DEVICE_EXT, dev, std::ptr::null()) };
        if dpy.is_null() {
            return Err(egl.error("eglGetPlatformDisplayEXT"));
        }
        let (mut major, mut minor) = (0, 0);
        // SAFETY: `dpy` is a valid display; the version pointers are valid.
        if unsafe { (egl.initialize)(dpy, &mut major, &mut minor) } == 0 {
            return Err(egl.error("eglInitialize"));
        }
        let d = Self {
            egl,
            dpy,
            cuda_device,
        };
        // SAFETY: `dpy` is initialized.
        let exts = egl_str(unsafe { (d.egl.query_string)(d.dpy, EGL_EXTENSIONS) });
        for need in [
            "EGL_EXT_image_dma_buf_import",
            "EGL_EXT_image_dma_buf_import_modifiers",
        ] {
            if !exts.split(' ').any(|e| e == need) {
                return err(format!("EGL display has no {need}"));
            }
        }
        Ok(d)
    }

    /// The modifiers for `fourcc` that import into a plain 2D texture
    /// (`external_only` is false), in driver order.
    pub(super) fn modifiers(&self, fourcc: u32) -> Vec<u64> {
        let q = self.egl.query_modifiers;
        let mut n = 0;
        // SAFETY: a null list with max 0 asks for the count only.
        let ok = unsafe {
            q(
                self.dpy,
                fourcc as EGLint,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut n,
            )
        };
        if ok == 0 || n <= 0 {
            return Vec::new();
        }
        let mut mods = vec![0u64; n as usize];
        let mut external = vec![0 as EGLBoolean; n as usize];
        // SAFETY: both arrays have room for `n` values.
        let ok = unsafe {
            q(
                self.dpy,
                fourcc as EGLint,
                n,
                mods.as_mut_ptr(),
                external.as_mut_ptr(),
                &mut n,
            )
        };
        if ok == 0 {
            return Vec::new();
        }
        mods.truncate(n.max(0) as usize);
        mods.into_iter()
            .zip(external)
            .filter(|(_, ext)| *ext == 0)
            .map(|(m, _)| m)
            .collect()
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: `dpy` is initialized and no context of it is current
        // (the `Gl` that owns the context drops first).
        unsafe { (self.egl.terminate)(self.dpy) };
    }
}

/// The attribute list for `eglCreateImage` of a DMA-BUF.
pub(super) fn image_attribs(buf: &DmaBuf<'_>) -> Vec<EGLAttrib> {
    use std::os::fd::AsRawFd;
    let mut a = vec![
        EGL_WIDTH,
        buf.width as EGLAttrib,
        EGL_HEIGHT,
        buf.height as EGLAttrib,
        EGL_LINUX_DRM_FOURCC_EXT,
        buf.fourcc as EGLAttrib,
        EGL_IMAGE_PRESERVED_KHR,
        1,
    ];
    for (p, keys) in buf.planes.iter().zip(PLANE_ATTRIBS) {
        a.extend_from_slice(&[
            keys[0],
            p.fd.as_raw_fd() as EGLAttrib,
            keys[1],
            p.offset as EGLAttrib,
            keys[2],
            p.pitch as EGLAttrib,
            keys[3],
            (buf.modifier & 0xffff_ffff) as EGLAttrib,
            keys[4],
            (buf.modifier >> 32) as EGLAttrib,
        ]);
    }
    a.push(EGL_NONE as EGLAttrib);
    a
}

/// GL functions.
struct GlFns {
    gen_textures: unsafe extern "C" fn(i32, *mut u32),
    delete_textures: unsafe extern "C" fn(i32, *const u32),
    bind_texture: unsafe extern "C" fn(u32, u32),
    tex_parameteri: unsafe extern "C" fn(u32, u32, i32),
    tex_image_2d: unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void),
    gen_framebuffers: unsafe extern "C" fn(i32, *mut u32),
    delete_framebuffers: unsafe extern "C" fn(i32, *const u32),
    bind_framebuffer: unsafe extern "C" fn(u32, u32),
    framebuffer_texture_2d: unsafe extern "C" fn(u32, u32, u32, u32, i32),
    check_framebuffer_status: unsafe extern "C" fn(u32) -> u32,
    blit_framebuffer: unsafe extern "C" fn(i32, i32, i32, i32, i32, i32, i32, i32, u32, u32),
    get_error: unsafe extern "C" fn() -> u32,
    image_target_texture: unsafe extern "C" fn(u32, *mut c_void),
}

/// Most DMA-BUF images that `Gl` keeps. A PipeWire stream cycles through
/// a small set of buffers (often 2 to 8).
const IMAGE_CACHE: usize = 8;
/// An image that no blit used in this many blits leaves the cache: its
/// buffer is likely gone (the stream negotiated new buffers).
const IMAGE_MAX_IDLE: u64 = 300;

/// The identity of a DMA-BUF frame: the device and inode of each plane
/// buffer, the plane layout and the format. The fds of a frame are
/// duplicates, so the fd numbers change from frame to frame, but the inode
/// of a buffer stays. An inode is not used again while a cached image
/// holds its buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImageKey {
    /// (device, inode, offset, pitch) of each plane.
    planes: Vec<(u64, u64, u32, u32)>,
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
}

impl ImageKey {
    /// The key of `buf`, or `None` when `fstat` of a plane fd fails.
    fn of(buf: &DmaBuf<'_>) -> Option<Self> {
        use std::os::fd::AsRawFd;
        let planes = buf
            .planes
            .iter()
            .map(|p| {
                // SAFETY: `st` is a valid out buffer; fstat of a live fd
                // writes it and touches no other memory.
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                (unsafe { libc::fstat(p.fd.as_raw_fd(), &mut st) } == 0)
                    .then_some((st.st_dev, st.st_ino, p.offset, p.pitch))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            planes,
            width: buf.width,
            height: buf.height,
            fourcc: buf.fourcc,
            modifier: buf.modifier,
        })
    }
}

/// A DMA-BUF imported as an EGLImage, with a texture and a read
/// framebuffer bound to it. The blit of a later frame in the same buffer
/// reuses it: the import (an `eglCreateImage` and its driver calls) runs
/// once per buffer, not once per frame.
struct Image {
    key: Option<ImageKey>,
    image: EGLImage,
    texture: u32,
    fbo: u32,
    /// The blit count at the last use.
    used: u64,
}

/// A surfaceless desktop GL context with a target texture for the blit.
pub(super) struct Gl {
    display: Display,
    ctx: EGLContext,
    fns: GlFns,
    /// The target texture and its draw framebuffer.
    target: u32,
    draw_fbo: u32,
    size: (u32, u32),
    /// Imported DMA-BUF buffers, at most `IMAGE_CACHE`.
    images: Vec<Image>,
    blits: u64,
}

// SAFETY: the context is only current while a `GlCurrent` guard lives on
// the calling thread and is released on drop. The owner uses it from one
// thread at a time.
unsafe impl Send for Gl {}

/// Holds the EGL context current on this thread and releases it on drop.
pub(super) struct GlCurrent<'a>(&'a mut Gl);

impl Drop for GlCurrent<'_> {
    fn drop(&mut self) {
        self.0.release_current();
    }
}

impl Gl {
    pub(super) fn new(display: Display) -> Result<Self, ImportError> {
        let egl = &display.egl;
        // SAFETY: plain EGL calls on an initialized display. The context
        // has no config (EGL_KHR_no_config_context) and no attributes.
        let ctx = unsafe {
            if (egl.bind_api)(EGL_OPENGL_API) == 0 {
                return Err(egl.error("eglBindAPI"));
            }
            (egl.create_context)(
                display.dpy,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                [EGL_NONE].as_ptr(),
            )
        };
        if ctx.is_null() {
            return Err(egl.error("eglCreateContext"));
        }
        let gpa = egl.get_proc_address;
        let load = || -> Result<GlFns, ImportError> {
            Ok(GlFns {
                gen_textures: load!(proc gpa, "glGenTextures"),
                delete_textures: load!(proc gpa, "glDeleteTextures"),
                bind_texture: load!(proc gpa, "glBindTexture"),
                tex_parameteri: load!(proc gpa, "glTexParameteri"),
                tex_image_2d: load!(proc gpa, "glTexImage2D"),
                gen_framebuffers: load!(proc gpa, "glGenFramebuffers"),
                delete_framebuffers: load!(proc gpa, "glDeleteFramebuffers"),
                bind_framebuffer: load!(proc gpa, "glBindFramebuffer"),
                framebuffer_texture_2d: load!(proc gpa, "glFramebufferTexture2D"),
                check_framebuffer_status: load!(proc gpa, "glCheckFramebufferStatus"),
                blit_framebuffer: load!(proc gpa, "glBlitFramebuffer"),
                get_error: load!(proc gpa, "glGetError"),
                image_target_texture: load!(proc gpa, "glEGLImageTargetTexture2DOES"),
            })
        };
        let fns = match load() {
            Ok(f) => f,
            Err(e) => {
                // SAFETY: `ctx` is a context of `dpy` that is not current.
                unsafe { (egl.destroy_context)(display.dpy, ctx) };
                return Err(e);
            }
        };
        let mut gl = Self {
            display,
            ctx,
            fns,
            target: 0,
            draw_fbo: 0,
            size: (0, 0),
            images: Vec::new(),
            blits: 0,
        };
        {
            let cur = gl.current()?;
            // SAFETY: the context is current; each out pointer has room for 1 name.
            unsafe {
                (cur.0.fns.gen_textures)(1, &mut cur.0.target);
                (cur.0.fns.gen_framebuffers)(1, &mut cur.0.draw_fbo);
            }
        }
        Ok(gl)
    }

    pub(super) fn display(&self) -> &Display {
        &self.display
    }

    /// Binds the desktop GL API. The binding is per thread, and
    /// `eglMakeCurrent` acts on the context of the bound API.
    fn bind_api(&self) -> Result<(), ImportError> {
        let egl = &self.display.egl;
        // SAFETY: eglBindAPI has no pointer arguments.
        if unsafe { (egl.bind_api)(EGL_OPENGL_API) } == 0 {
            return Err(egl.error("eglBindAPI"));
        }
        Ok(())
    }

    /// The size of the target texture.
    pub(super) fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Makes the context current on this thread until the guard drops.
    pub(super) fn current(&mut self) -> Result<GlCurrent<'_>, ImportError> {
        self.make_current()?;
        Ok(GlCurrent(self))
    }

    fn make_current(&self) -> Result<(), ImportError> {
        self.bind_api()?;
        let egl = &self.display.egl;
        // SAFETY: surfaceless make current (EGL_KHR_surfaceless_context) of
        // a valid context.
        if unsafe {
            (egl.make_current)(
                self.display.dpy,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                self.ctx,
            )
        } == 0
        {
            return Err(egl.error("eglMakeCurrent"));
        }
        Ok(())
    }

    /// Makes no context current on this thread.
    fn release_current(&self) {
        let _ = self.bind_api();
        let egl = &self.display.egl;
        // SAFETY: releasing the current context needs no valid context.
        unsafe {
            (egl.make_current)(
                self.display.dpy,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
    }

    fn drain_gl_errors(&self) -> u32 {
        let mut first = 0;
        for _ in 0..64 {
            // SAFETY: the context is current.
            let e = unsafe { (self.fns.get_error)() };
            if e == 0 {
                break;
            }
            if first == 0 {
                first = e;
            }
        }
        first
    }

    fn gl_error(&self, what: &str) -> Result<(), ImportError> {
        match self.drain_gl_errors() {
            0 => Ok(()),
            e => err(format!("{what}: GL error {e:#x}")),
        }
    }

    /// Blits `buf` into the target texture, scaling to the target texture size
    /// when it differs from `buf`. Call `target` first. GL queues the blit; a
    /// CUDA map of the target waits for it. The first frame of a buffer imports
    /// the buffer (an EGLImage); later frames of the same buffer reuse the
    /// import. The context is current.
    fn blit_current(&mut self, buf: &DmaBuf<'_>) -> Result<(), ImportError> {
        self.blits += 1;
        self.drop_idle_images();
        let key = ImageKey::of(buf);
        let index = match key
            .as_ref()
            .and_then(|k| self.images.iter().position(|i| i.key.as_ref() == Some(k)))
        {
            Some(i) => i,
            None => {
                let image = self.import(buf, key)?;
                if self.images.len() >= IMAGE_CACHE
                    && let Some(lru) = (0..self.images.len()).min_by_key(|&i| self.images[i].used)
                {
                    let old = self.images.swap_remove(lru);
                    self.destroy_image(old);
                }
                self.images.push(image);
                self.images.len() - 1
            }
        };
        self.images[index].used = self.blits;
        let fbo = self.images[index].fbo;
        let f = &self.fns;
        let (sw, sh) = (buf.width as i32, buf.height as i32);
        let (dw, dh) = (self.size.0 as i32, self.size.1 as i32);
        let filter = if (sw, sh) == (dw, dh) {
            GL_NEAREST as u32
        } else {
            GL_LINEAR as u32
        };
        // SAFETY: the context is current; both framebuffers are complete
        // framebuffers of this context.
        let r = unsafe {
            (f.bind_framebuffer)(GL_READ_FRAMEBUFFER, fbo);
            (f.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, self.draw_fbo);
            (f.blit_framebuffer)(0, 0, sw, sh, 0, 0, dw, dh, GL_COLOR_BUFFER_BIT, filter);
            (f.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, 0);
            (f.bind_framebuffer)(GL_READ_FRAMEBUFFER, 0);
            self.gl_error("DMA-BUF blit")
        };
        // An image with no key (fstat failed) cannot be found again.
        if self.images[index].key.is_none() {
            let image = self.images.swap_remove(index);
            self.destroy_image(image);
        }
        r
    }

    /// Imports `buf` as an EGLImage with a texture and a complete read
    /// framebuffer. The context is current.
    fn import(&mut self, buf: &DmaBuf<'_>, key: Option<ImageKey>) -> Result<Image, ImportError> {
        let egl = &self.display.egl;
        let attribs = image_attribs(buf);
        // SAFETY: `attribs` is an EGL_NONE-terminated list whose fds live
        // during the call. EGL_LINUX_DMA_BUF_EXT takes no context and no
        // client buffer.
        let image = unsafe {
            (egl.create_image)(
                self.display.dpy,
                std::ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                std::ptr::null_mut(),
                attribs.as_ptr(),
            )
        };
        if image.is_null() {
            let e = egl.error("eglCreateImage");
            return Err(ImportError::rejected(e.msg));
        }
        let mut out = Image {
            key,
            image,
            texture: 0,
            fbo: 0,
            used: self.blits,
        };
        let f = &self.fns;
        // SAFETY: the context is current and `image` is valid. The new
        // names belong to this context.
        let status = unsafe {
            (f.gen_textures)(1, &mut out.texture);
            (f.bind_texture)(GL_TEXTURE_2D, out.texture);
            (f.image_target_texture)(GL_TEXTURE_2D, image);
            (f.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
            (f.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
            (f.bind_texture)(GL_TEXTURE_2D, 0);
            (f.gen_framebuffers)(1, &mut out.fbo);
            (f.bind_framebuffer)(GL_READ_FRAMEBUFFER, out.fbo);
            (f.framebuffer_texture_2d)(
                GL_READ_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                out.texture,
                0,
            );
            let status = (f.check_framebuffer_status)(GL_READ_FRAMEBUFFER);
            (f.bind_framebuffer)(GL_READ_FRAMEBUFFER, 0);
            status
        };
        let gl_err = self.drain_gl_errors();
        if status != GL_FRAMEBUFFER_COMPLETE || gl_err != 0 {
            self.destroy_image(out);
            let msg = if status != GL_FRAMEBUFFER_COMPLETE {
                format!("DMA-BUF framebuffer status {status:#x}")
            } else {
                format!("DMA-BUF import GL error {gl_err:#x}")
            };
            return Err(ImportError::rejected(msg));
        }
        Ok(out)
    }

    /// Frees an image. The context is current.
    fn destroy_image(&self, image: Image) {
        let f = &self.fns;
        // SAFETY: the context is current; the names and the image belong
        // to it and no framebuffer binding refers to them.
        unsafe {
            (f.delete_framebuffers)(1, &image.fbo);
            (f.delete_textures)(1, &image.texture);
            (self.display.egl.destroy_image)(self.display.dpy, image.image);
        }
    }

    /// Frees the images that no blit used for `IMAGE_MAX_IDLE` blits. The
    /// context is current.
    fn drop_idle_images(&mut self) {
        let now = self.blits;
        while let Some(i) = self
            .images
            .iter()
            .position(|i| now - i.used > IMAGE_MAX_IDLE)
        {
            let image = self.images.swap_remove(i);
            self.destroy_image(image);
        }
    }
}

impl GlCurrent<'_> {
    /// Makes the target texture `width` x `height` (RGBA8) if its size is
    /// different. Returns the GL name of the target texture and `true` if
    /// it is new (the caller registers it with CUDA again).
    pub(super) fn target(&mut self, width: u32, height: u32) -> Result<(u32, bool), ImportError> {
        let gl = &mut *self.0;
        if gl.size == (width, height) {
            return Ok((gl.target, false));
        }
        // Clear size before replacing the texture so a failed resize does not
        // leave a stale size pointing at an incomplete texture.
        gl.size = (0, 0);
        let f = &gl.fns;
        // SAFETY: the context is current. A new texture name drops the
        // old storage. No mipmaps: the texture is complete with NEAREST,
        // which CUDA needs to register it.
        unsafe {
            (f.delete_textures)(1, &gl.target);
            (f.gen_textures)(1, &mut gl.target);
            (f.bind_texture)(GL_TEXTURE_2D, gl.target);
            (f.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
            (f.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
            (f.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA8,
                width as i32,
                height as i32,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                std::ptr::null(),
            );
            (f.bind_texture)(GL_TEXTURE_2D, 0);
            (f.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, gl.draw_fbo);
            (f.framebuffer_texture_2d)(
                GL_DRAW_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                gl.target,
                0,
            );
            let status = (f.check_framebuffer_status)(GL_DRAW_FRAMEBUFFER);
            (f.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, 0);
            if status != GL_FRAMEBUFFER_COMPLETE {
                gl.drain_gl_errors();
                return err(format!("target framebuffer status {status:#x}"));
            }
            gl.gl_error("target texture")?;
        }
        gl.size = (width, height);
        Ok((gl.target, true))
    }

    /// Blits `buf` into the target texture.
    pub(super) fn blit(&mut self, buf: &DmaBuf<'_>) -> Result<(), ImportError> {
        self.0.blit_current(buf)
    }
}

impl Drop for Gl {
    fn drop(&mut self) {
        if let Ok(cur) = self.current() {
            for image in std::mem::take(&mut cur.0.images) {
                cur.0.destroy_image(image);
            }
            // SAFETY: the context is current; the names belong to it.
            unsafe {
                (cur.0.fns.delete_framebuffers)(1, &cur.0.draw_fbo);
                (cur.0.fns.delete_textures)(1, &cur.0.target);
            }
        }
        let egl = &self.display.egl;
        // SAFETY: the context is a context of `dpy` and not current.
        unsafe { (egl.destroy_context)(self.display.dpy, self.ctx) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::DmaBufPlane;
    use std::os::fd::{AsFd, AsRawFd};

    #[test]
    fn image_attribs_per_plane() {
        let file = std::fs::File::open("/dev/null").unwrap();
        let fd = file.as_fd();
        let plane = |offset| DmaBufPlane {
            fd,
            offset,
            pitch: 7680,
        };
        let buf = DmaBuf {
            width: 1920,
            height: 1080,
            fourcc: 0x3432_5258,
            modifier: 0x0300_0000_0060_6014,
            planes: vec![plane(0), plane(64)],
        };
        let a = image_attribs(&buf);
        assert_eq!(*a.last().unwrap(), EGL_NONE as EGLAttrib);
        let find = |k| a[a.iter().position(|&x| x == k).unwrap() + 1];
        assert_eq!(find(EGL_WIDTH), 1920);
        assert_eq!(find(PLANE_ATTRIBS[0][0]), fd.as_raw_fd() as EGLAttrib);
        assert_eq!(find(PLANE_ATTRIBS[1][1]), 64);
        assert_eq!(find(PLANE_ATTRIBS[1][2]), 7680);
        assert_eq!(find(PLANE_ATTRIBS[0][3]), 0x0060_6014);
        assert_eq!(find(PLANE_ATTRIBS[0][4]), 0x0300_0000);
        assert!(!a.contains(&PLANE_ATTRIBS[2][0]));
    }
}
