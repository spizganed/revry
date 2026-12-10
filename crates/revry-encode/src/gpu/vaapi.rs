//! AMD and Intel importer: DMA-BUF -> FFmpeg DRM PRIME frame -> VA-API NV12
//! frame (filter graph `hwmap=derive_device=vaapi,scale_vaapi=format=nv12`,
//! the same chain as the FFmpeg `kmsgrab` example).
//!
//! The modifier list comes from the EGL device of the same render node.
//! Not tested on hardware.
//!
//! All unsafe FFmpeg filter and DRM calls of the importer are in this
//! module.

use std::ffi::{CString, c_void};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::Path;

use ffmpeg_next::ffi;
use ffmpeg_next::frame;
use libloading::Library;

use super::egl::{DeviceMatch, Display};
use super::{BufRef, DmaBuf, ImportError, av_check, err, hw_device, hw_frames, sw_format};

/// For each plane, the index of its DRM object. Planes with the same
/// buffer key (device and inode of the fd) share one object. Returns the
/// object index of each plane and the first plane of each object.
pub(crate) fn drm_objects(keys: &[(u64, u64)]) -> (Vec<usize>, Vec<usize>) {
    let mut first = Vec::new();
    let mut index = Vec::with_capacity(keys.len());
    for (i, k) in keys.iter().enumerate() {
        match first.iter().position(|&p: &usize| keys[p] == *k) {
            Some(o) => index.push(o),
            None => {
                index.push(first.len());
                first.push(i);
            }
        }
    }
    (index, first)
}

/// Device and inode of an fd: the identity of a DMA-BUF.
fn buffer_key(fd: BorrowedFd<'_>) -> Result<(u64, u64), ImportError> {
    // SAFETY: `st` is a valid out buffer and `fd` is open.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return err(format!("fstat: {}", std::io::Error::last_os_error()));
    }
    Ok((st.st_dev, st.st_ino))
}

/// Size of a DMA-BUF in bytes (0 if unknown).
fn buffer_size(fd: BorrowedFd<'_>) -> usize {
    // SAFETY: lseek on an open fd. A DMA-BUF gives its size at SEEK_END.
    // The offset of a DMA-BUF fd does not affect the import.
    let end = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
    usize::try_from(end).unwrap_or(0)
}

/// A filter graph from DRM PRIME frames to VA-API NV12 frames.
struct Graph {
    graph: *mut ffi::AVFilterGraph,
    src: *mut ffi::AVFilterContext,
    sink: *mut ffi::AVFilterContext,
}

/// VA-API filter graph description for mapping and optional downscaling.
fn filter_chain(src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> String {
    if (src_w, src_h) == (out_w, out_h) {
        "hwmap=derive_device=vaapi,scale_vaapi=format=nv12".into()
    } else {
        format!("hwmap=derive_device=vaapi,scale_vaapi=w={out_w}:h={out_h}:format=nv12")
    }
}

impl Graph {
    fn new(
        drm_frames: &BufRef,
        width: u32,
        height: u32,
        out_w: u32,
        out_h: u32,
    ) -> Result<Self, ImportError> {
        // SAFETY: plain libavfilter setup. The graph owns the filters;
        // `Graph::drop` frees it, also on an early error return.
        unsafe {
            let graph = ffi::avfilter_graph_alloc();
            if graph.is_null() {
                return err("avfilter_graph_alloc failed");
            }
            let mut g = Self {
                graph,
                src: std::ptr::null_mut(),
                sink: std::ptr::null_mut(),
            };
            g.src = ffi::avfilter_graph_alloc_filter(
                graph,
                ffi::avfilter_get_by_name(c"buffer".as_ptr()),
                c"in".as_ptr(),
            );
            if g.src.is_null() {
                return err("no buffer filter");
            }
            let par = ffi::av_buffersrc_parameters_alloc();
            if par.is_null() {
                return err("av_buffersrc_parameters_alloc failed");
            }
            (*par).format = ffi::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
            (*par).width = width as i32;
            (*par).height = height as i32;
            (*par).time_base = ffi::AVRational {
                num: 1,
                den: 1_000_000,
            };
            (*par).sample_aspect_ratio = ffi::AVRational { num: 1, den: 1 };
            // The filter takes its own reference.
            (*par).hw_frames_ctx = drm_frames.as_ptr();
            let ret = ffi::av_buffersrc_parameters_set(g.src, par);
            ffi::av_free(par.cast());
            av_check(ret, "av_buffersrc_parameters_set")?;
            av_check(
                ffi::avfilter_init_str(g.src, std::ptr::null()),
                "buffer init",
            )?;
            av_check(
                ffi::avfilter_graph_create_filter(
                    &mut g.sink,
                    ffi::avfilter_get_by_name(c"buffersink".as_ptr()),
                    c"out".as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    graph,
                ),
                "buffersink",
            )?;
            let mut outputs = ffi::avfilter_inout_alloc();
            let mut inputs = ffi::avfilter_inout_alloc();
            if outputs.is_null() || inputs.is_null() {
                ffi::avfilter_inout_free(&mut outputs);
                ffi::avfilter_inout_free(&mut inputs);
                return err("avfilter_inout_alloc failed");
            }
            (*outputs).name = ffi::av_strdup(c"in".as_ptr());
            (*outputs).filter_ctx = g.src;
            (*inputs).name = ffi::av_strdup(c"out".as_ptr());
            (*inputs).filter_ctx = g.sink;
            let chain = CString::new(filter_chain(width, height, out_w, out_h)).expect("no NUL");
            let ret = ffi::avfilter_graph_parse_ptr(
                graph,
                chain.as_ptr(),
                &mut inputs,
                &mut outputs,
                std::ptr::null_mut(),
            );
            ffi::avfilter_inout_free(&mut outputs);
            ffi::avfilter_inout_free(&mut inputs);
            av_check(ret, "avfilter_graph_parse_ptr")?;
            av_check(
                ffi::avfilter_graph_config(graph, std::ptr::null_mut()),
                "avfilter_graph_config",
            )?;
            Ok(g)
        }
    }
}

impl Graph {
    /// Removes the frames that wait at the sink.
    fn discard(&self) {
        let mut f = frame::Video::empty();
        // SAFETY: `sink` is a valid buffersink and `f` is a valid AVFrame
        // that is unreffed after each receive before reuse.
        while unsafe { ffi::av_buffersink_get_frame(self.sink, f.as_mut_ptr()) } >= 0 {
            unsafe { ffi::av_frame_unref(f.as_mut_ptr()) };
        }
    }
}

impl Drop for Graph {
    fn drop(&mut self) {
        // SAFETY: the graph and its filters belong to this value.
        unsafe { ffi::avfilter_graph_free(&mut self.graph) };
    }
}

/// `vaSyncSurface` from libva, loaded at run time.
struct Va {
    _lib: Library,
    sync_surface: unsafe extern "C" fn(*mut c_void, u32) -> i32,
}

impl Va {
    fn load() -> Result<Self, ImportError> {
        // SAFETY: libva runs no init code that depends on us. FFmpeg loads
        // the same library for VA-API.
        let lib = unsafe { Library::new("libva.so.2") }
            .map_err(|e| ImportError::new(format!("libva.so.2: {e}")))?;
        // SAFETY: the symbol has the C type of `vaSyncSurface` (`va.h`).
        let sync_surface = *unsafe { lib.get(b"vaSyncSurface\0") }
            .map_err(|e| ImportError::new(format!("vaSyncSurface: {e}")))?;
        Ok(Self {
            sync_surface,
            _lib: lib,
        })
    }

    /// Waits until the GPU has finished all work on the surface of the
    /// VA-API frame `f`. The work includes the read of the DMA-BUF.
    fn sync(&self, f: &frame::Video) -> Result<(), ImportError> {
        // SAFETY: `f` is a VA-API frame that the graph made: `data[3]` is
        // the `VASurfaceID`, and its frames context has a device context
        // whose `hwctx` is an `AVVAAPIDeviceContext` with the `VADisplay`.
        let ret = unsafe {
            let fr = f.as_ptr();
            let frames = (*(*fr).hw_frames_ctx).data.cast::<ffi::AVHWFramesContext>();
            let dev = (*(*frames).device_ctx)
                .hwctx
                .cast::<ffi::AVVAAPIDeviceContext>();
            (self.sync_surface)((*dev).display, (*fr).data[3] as usize as u32)
        };
        if ret == 0 {
            Ok(())
        } else {
            err(format!("vaSyncSurface: VA error {ret}"))
        }
    }
}

/// Cached DRM frames context and filter graph for one input/output geometry.
struct VaapiState {
    graph: Graph,
    frames: BufRef,
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    fourcc: u32,
}

/// The AMD and Intel importer.
pub struct VaapiImporter {
    va: Va,
    display: Display,
    drm: BufRef,
    state: Option<VaapiState>,
}

// SAFETY: the graph and the contexts have no thread affinity. The owner
// uses the importer from one thread at a time (`&mut self`).
unsafe impl Send for VaapiImporter {}

impl VaapiImporter {
    pub(super) fn open(node: &Path) -> Result<Self, ImportError> {
        let display = Display::open(DeviceMatch::RenderNode(node))?;
        let drm = hw_device(
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_DRM,
            Some(&node.to_string_lossy()),
        )?;
        Ok(Self {
            va: Va::load()?,
            display,
            drm,
            state: None,
        })
    }

    pub(super) fn modifiers(&self, fourcc: u32) -> Vec<u64> {
        self.display.modifiers(fourcc)
    }

    pub(super) fn import(
        &mut self,
        buf: &DmaBuf<'_>,
        out_w: u32,
        out_h: u32,
    ) -> Result<frame::Video, ImportError> {
        let (w, h, f) = (buf.width, buf.height, buf.fourcc);
        let reuse = matches!(
            &self.state,
            Some(s) if (s.src_w, s.src_h, s.out_w, s.out_h, s.fourcc) == (w, h, out_w, out_h, f)
        );
        if !reuse {
            let sw = sw_format(f).ok_or_else(|| ImportError::new(format!("format {f:#x}")))?;
            self.state = None;
            let frames = hw_frames(
                &self.drm,
                ffi::AVPixelFormat::AV_PIX_FMT_DRM_PRIME,
                sw,
                w,
                h,
                0,
            )?;
            let graph = Graph::new(&frames, w, h, out_w, out_h)?;
            self.state = Some(VaapiState {
                graph,
                frames,
                src_w: w,
                src_h: h,
                out_w,
                out_h,
                fourcc: f,
            });
        }
        let s = self.state.as_ref().expect("state is set");
        let result = convert(&s.graph, &s.frames, buf).and_then(|out| {
            // The graph has read the DMA-BUF only when the GPU is done.
            self.va.sync(&out)?;
            Ok(out)
        });
        match &result {
            // The driver rejects the buffer: the caller drops the modifier
            // and the next frame needs a new graph.
            Err(e) if e.rejected => self.state = None,
            // A transient error keeps the graph, so its output frames
            // context stays the one that the encoder uses. Frames that a
            // failed run left in the graph could be old (and could
            // hold fds that the caller closes): remove them.
            Err(_) => {
                if let Some(s) = &self.state {
                    s.graph.discard();
                }
            }
            Ok(_) => {}
        }
        result
    }
}

/// Turns a negative return value of the graph into an error. `hwmap`
/// returns EINVAL or ENOSYS for a buffer that the driver cannot map: the
/// driver rejects the buffer. Any other error is transient.
fn graph_check(ret: i32, what: &str) -> Result<i32, ImportError> {
    av_check(ret, what).map_err(|e| {
        if ret == -libc::EINVAL || ret == -libc::ENOSYS {
            ImportError::rejected(e.msg)
        } else {
            e
        }
    })
}

/// Runs one DMA-BUF through the graph. The result is a VA-API frame whose
/// GPU work can still run.
fn convert(graph: &Graph, frames: &BufRef, buf: &DmaBuf<'_>) -> Result<frame::Video, ImportError> {
    let (w, h, f) = (buf.width, buf.height, buf.fourcc);
    {
        let keys = buf
            .planes
            .iter()
            .map(|p| buffer_key(p.fd))
            .collect::<Result<Vec<_>, _>>()?;
        let (index, first) = drm_objects(&keys);
        let mut input = frame::Video::empty();
        let mut out = frame::Video::empty();
        // SAFETY: the descriptor is zeroed FFmpeg memory that `buf[0]` of
        // the frame owns (default free). Plane and object counts are at
        // most 4 (checked in `Importer::import`). The fds stay open until
        // this function returns, and the graph maps the frame to a VA-API
        // surface (vaCreateSurfaces imports the fds) before it returns the
        // output frame.
        unsafe {
            let size = std::mem::size_of::<ffi::AVDRMFrameDescriptor>();
            let desc = ffi::av_mallocz(size).cast::<ffi::AVDRMFrameDescriptor>();
            if desc.is_null() {
                return err("av_mallocz failed");
            }
            let owner = ffi::av_buffer_create(desc.cast(), size, None, std::ptr::null_mut(), 0);
            if owner.is_null() {
                ffi::av_free(desc.cast());
                return err("av_buffer_create failed");
            }
            let d = &mut *desc;
            d.nb_objects = first.len() as i32;
            for (o, &p) in first.iter().enumerate() {
                let fd = buf.planes[p].fd;
                d.objects[o].fd = fd.as_raw_fd();
                d.objects[o].size = buffer_size(fd);
                d.objects[o].format_modifier = buf.modifier;
            }
            d.nb_layers = 1;
            d.layers[0].format = f;
            d.layers[0].nb_planes = buf.planes.len() as i32;
            for (i, p) in buf.planes.iter().enumerate() {
                d.layers[0].planes[i].object_index = index[i] as i32;
                d.layers[0].planes[i].offset = p.offset as isize;
                d.layers[0].planes[i].pitch = p.pitch as isize;
            }
            let fr = input.as_mut_ptr();
            (*fr).format = ffi::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
            (*fr).width = w as i32;
            (*fr).height = h as i32;
            (*fr).data[0] = desc.cast();
            (*fr).buf[0] = owner;
            (*fr).hw_frames_ctx = frames.new_ref()?.into_raw();
            graph_check(
                ffi::av_buffersrc_add_frame_flags(graph.src, fr, 0),
                "av_buffersrc_add_frame",
            )?;
            graph_check(
                ffi::av_buffersink_get_frame(graph.sink, out.as_mut_ptr()),
                "av_buffersink_get_frame",
            )?;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_map_errors_are_rejections() {
        for ret in [-libc::EINVAL, -libc::ENOSYS] {
            assert!(graph_check(ret, "x").unwrap_err().rejected);
        }
        for ret in [-libc::ENOMEM, -libc::EIO, -libc::EAGAIN] {
            assert!(!graph_check(ret, "x").unwrap_err().rejected);
        }
        assert_eq!(graph_check(0, "x"), Ok(0));
    }

    #[test]
    fn planes_of_one_buffer_share_an_object() {
        let (index, first) = drm_objects(&[(1, 10), (1, 10)]);
        assert_eq!(index, vec![0, 0]);
        assert_eq!(first, vec![0]);
        let (index, first) = drm_objects(&[(1, 10), (1, 11), (1, 10)]);
        assert_eq!(index, vec![0, 1, 0]);
        assert_eq!(first, vec![0, 1]);
        let (index, first) = drm_objects(&[]);
        assert!(index.is_empty() && first.is_empty());
    }

    #[test]
    fn filter_chain_adds_scale_only_when_resized() {
        assert_eq!(
            filter_chain(1920, 1080, 1920, 1080),
            "hwmap=derive_device=vaapi,scale_vaapi=format=nv12"
        );
        assert_eq!(
            filter_chain(3840, 2160, 2560, 1440),
            "hwmap=derive_device=vaapi,scale_vaapi=w=2560:h=1440:format=nv12"
        );
    }
}
