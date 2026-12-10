//! Linux DRM timeline syncobj helpers for PipeWire explicit sync.

use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;

const DRM_CAP_SYNCOBJ_TIMELINE: u64 = 0x14;
const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL: u32 = 1 << 0;
const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT: u32 = 1 << 1;

#[repr(C)]
struct DrmGetCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
struct DrmSyncobjDestroy {
    handle: u32,
    pad: u32,
}

#[repr(C)]
struct DrmSyncobjHandle {
    handle: u32,
    flags: u32,
    fd: i32,
    pad: u32,
    point: u64,
}

#[repr(C)]
struct DrmSyncobjTimelineWait {
    handles: u64,
    points: u64,
    timeout_nsec: i64,
    count_handles: u32,
    flags: u32,
    first_signaled: u32,
    pad: u32,
    deadline_nsec: u64,
}

#[repr(C)]
struct DrmSyncobjTimelineArray {
    handles: u64,
    points: u64,
    count_handles: u32,
    flags: u32,
}

const fn drm_iowr<T>(nr: u8) -> libc::Ioctl {
    let dir: u32 = 3;
    let ty: u32 = b'd' as u32;
    let size: u32 = std::mem::size_of::<T>() as u32;
    ((dir << 30) | (size << 16) | (ty << 8) | (nr as u32)) as libc::Ioctl
}

const DRM_IOCTL_GET_CAP: libc::Ioctl = drm_iowr::<DrmGetCap>(0x0c);
const DRM_IOCTL_SYNCOBJ_DESTROY: libc::Ioctl = drm_iowr::<DrmSyncobjDestroy>(0xc0);
const DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE: libc::Ioctl = drm_iowr::<DrmSyncobjHandle>(0xc2);
const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT: libc::Ioctl = drm_iowr::<DrmSyncobjTimelineWait>(0xca);
const DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL: libc::Ioctl = drm_iowr::<DrmSyncobjTimelineArray>(0xcd);

/// Handle to a DRM render node that supports timeline syncobjs.
#[derive(Clone)]
pub struct SyncTimelineDevice {
    fd: Arc<OwnedFd>,
}

impl SyncTimelineDevice {
    /// Opens the first DRM render node in `/dev/dri` with timeline syncobj support.
    pub fn open() -> Option<Self> {
        Self::open_in(Path::new("/dev/dri"))
    }

    fn open_in(dir: &Path) -> Option<Self> {
        let mut nodes: Vec<_> = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("renderD"))
            })
            .collect();
        nodes.sort();
        for path in nodes {
            let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
                continue;
            };
            if supports_timeline(file.as_raw_fd()) {
                return Some(Self {
                    fd: Arc::new(file.into()),
                });
            }
        }
        None
    }

    /// Waits up to `timeout_ms` for `point` on `syncobj_fd` to signal.
    pub fn wait(&self, syncobj_fd: i32, point: u64, timeout_ms: u64) -> Result<(), i32> {
        let handle = self.import(syncobj_fd)?;
        let res = self.wait_handle(handle, point, timeout_ms);
        self.destroy(handle);
        res
    }

    /// Signals `point` on `syncobj_fd`.
    pub fn signal(&self, syncobj_fd: i32, point: u64) -> Result<(), i32> {
        let handle = self.import(syncobj_fd)?;
        let res = self.signal_handle(handle, point);
        self.destroy(handle);
        res
    }

    fn import(&self, syncobj_fd: i32) -> Result<u32, i32> {
        let mut req = DrmSyncobjHandle {
            handle: 0,
            flags: 0,
            fd: syncobj_fd,
            pad: 0,
            point: 0,
        };
        ioctl_retry(
            self.fd.as_raw_fd(),
            DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE,
            &mut req,
        )?;
        Ok(req.handle)
    }

    fn wait_handle(&self, handle: u32, point: u64, timeout_ms: u64) -> Result<(), i32> {
        let now_ns = monotonic_ns();
        let timeout_nsec = now_ns.saturating_add(timeout_ms.saturating_mul(1_000_000) as i64);
        let mut req = DrmSyncobjTimelineWait {
            handles: (&handle as *const u32) as u64,
            points: (&point as *const u64) as u64,
            timeout_nsec,
            count_handles: 1,
            flags: DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
            first_signaled: 0,
            pad: 0,
            deadline_nsec: 0,
        };
        ioctl_retry(
            self.fd.as_raw_fd(),
            DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT,
            &mut req,
        )
    }

    fn signal_handle(&self, handle: u32, point: u64) -> Result<(), i32> {
        let mut req = DrmSyncobjTimelineArray {
            handles: (&handle as *const u32) as u64,
            points: (&point as *const u64) as u64,
            count_handles: 1,
            flags: 0,
        };
        ioctl_retry(
            self.fd.as_raw_fd(),
            DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL,
            &mut req,
        )
    }

    fn destroy(&self, handle: u32) {
        let mut req = DrmSyncobjDestroy { handle, pad: 0 };
        let _ = ioctl_retry(self.fd.as_raw_fd(), DRM_IOCTL_SYNCOBJ_DESTROY, &mut req);
    }
}

fn supports_timeline(drm_fd: i32) -> bool {
    let mut cap = DrmGetCap {
        capability: DRM_CAP_SYNCOBJ_TIMELINE,
        value: 0,
    };
    ioctl_retry(drm_fd, DRM_IOCTL_GET_CAP, &mut cap).is_ok() && cap.value != 0
}

fn ioctl_retry<T>(fd: i32, request: libc::Ioctl, arg: &mut T) -> Result<(), i32> {
    loop {
        // SAFETY: `arg` is a valid C-repr DRM ioctl struct matching `request`.
        let ret = unsafe { libc::ioctl(fd, request, arg as *mut T) };
        if ret == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if err != libc::EINTR {
            return Err(err);
        }
    }
}

fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid writable `timespec`.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_struct_sizes_match_linux_uapi() {
        assert_eq!(std::mem::size_of::<DrmGetCap>(), 16);
        assert_eq!(std::mem::size_of::<DrmSyncobjDestroy>(), 8);
        assert_eq!(std::mem::size_of::<DrmSyncobjHandle>(), 24);
        assert_eq!(std::mem::size_of::<DrmSyncobjTimelineWait>(), 48);
        assert_eq!(std::mem::size_of::<DrmSyncobjTimelineArray>(), 24);
    }

    #[test]
    fn open_in_empty_dir_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(SyncTimelineDevice::open_in(dir.path()).is_none());
    }
}
