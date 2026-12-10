//! IPC between `revry-daemon` and its clients.
//!
//! Transport: Unix domain socket. Frame: `u32` little-endian length, then a
//! `postcard` payload.

use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Largest accepted payload, in bytes.
pub const MAX_FRAME_SIZE: u32 = 1024 * 1024;

/// A command from a client to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Clip,
    Status,
    Pause,
    Resume,
    Shutdown,
    /// Ask for the GPU, the profiles and the hotkey. The daemon answers
    /// `Response::Info`.
    Info,
    /// The daemon answers `Ok`, stops, and starts itself again with the
    /// same arguments. It reads `config.toml` again.
    Restart,
    /// Shrink a clip file to at most `target_mb` MB. The daemon answers
    /// when the job ends.
    Shrink {
        input: PathBuf,
        target_mb: u32,
    },
}

/// The daemon state that `Request::Status` reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusInfo {
    /// Capture and encode run and fill the buffer.
    pub buffering: bool,
    /// The user paused the buffer.
    pub paused: bool,
    /// The user cancelled the portal dialog or stopped the screen share.
    /// No capture runs until the user resumes.
    pub halted: bool,
    /// Seconds of content in the live buffer. 0 when no pipeline runs.
    pub buffer_seconds: u32,
    /// Seconds in the kept buffer of the last pipeline. A clip uses it
    /// while the live buffer is empty. 0 when it is too old.
    pub retained_seconds: u32,
    /// Video frames dropped because the encoder was late, since start.
    pub drops: u64,
    /// How to bind the save key by hand, when no backend could bind it.
    /// `None` while a backend still binds and when a key is bound.
    pub hotkey_hint: Option<String>,
}

/// Which hotkey backend runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HotkeyBackend {
    /// No backend is bound.
    #[default]
    None,
    Portal,
    X11,
    Evdev,
}

/// The save-clip hotkey state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyInfo {
    pub backend: HotkeyBackend,
    /// The key that is bound now, as the backend describes it (the portal
    /// `trigger_description`, else the config key such as `Alt+F10`).
    /// `None` until a backend binds.
    pub trigger: Option<String>,
    /// How to bind the key by hand. `None` while a backend still binds
    /// and when a key is bound.
    pub hint: Option<String>,
}

/// What `Request::Info` reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonInfo {
    /// The selected GPU as a PCI id `vendor:device` (lower-case hex).
    /// `None`: no GPU found, or `--synthetic`.
    pub gpu: Option<String>,
    pub vendor: Option<crate::profile::Vendor>,
    /// The profile the probe picks, with the probed B-frame limit. The
    /// config `profile` key and the `[encode]` overrides do not apply.
    pub recommended: Option<crate::profile::GpuProfile>,
    /// The profile the recorder uses now: config key and `[encode]`
    /// overrides applied, B-frames clamped.
    pub active: Option<crate::profile::GpuProfile>,
    /// Why no profile resolved, if so.
    pub profile_error: Option<String>,
    pub hotkey: HotkeyInfo,
}

/// The daemon answer to a `Request`.
// `Info` is rare and one value at a time, so a box would only add noise.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Ok,
    Status(StatusInfo),
    Info(DaemonInfo),
    /// The saved clip file.
    Clip(PathBuf),
    /// The shrunk file, next to the input.
    Shrunk(PathBuf),
    Error(String),
}

/// How long a client waits for the answer to `req`. `None`: no limit.
///
/// A Shrink job has no length limit: it ends with the job, and the daemon
/// ends the job when the client leaves. A clip save writes the whole
/// buffer to disk, which can take long on a slow disk. All other requests
/// answer at once (`Resume` does not wait for the portal dialog).
pub fn reply_timeout(req: &Request) -> Option<Duration> {
    match req {
        Request::Shrink { .. } => None,
        Request::Clip => Some(Duration::from_secs(120)),
        _ => Some(Duration::from_secs(10)),
    }
}

/// Write one frame.
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> io::Result<()> {
    let payload = postcard::to_stdvec(msg).map_err(invalid_data)?;
    let len = u32::try_from(payload.len())
        .ok()
        .filter(|len| *len <= MAX_FRAME_SIZE)
        .ok_or_else(|| invalid_data("frame too large"))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&payload)?;
    writer.flush()
}

/// Read one frame. A closed stream gives `UnexpectedEof`.
pub fn read_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> io::Result<T> {
    let mut len_bytes = [0u8; 4];
    reader.read_exact(&mut len_bytes)?;
    let len = u32::from_le_bytes(len_bytes);
    if len > MAX_FRAME_SIZE {
        return Err(invalid_data("frame too large"));
    }
    let mut payload = vec![0u8; len as usize];
    reader.read_exact(&mut payload)?;
    postcard::from_bytes(&payload).map_err(invalid_data)
}

fn invalid_data<E: ToString>(err: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

/// Default socket path: `$XDG_RUNTIME_DIR/revry/daemon.sock`, else
/// `/tmp/revry-$UID/daemon.sock`.
pub fn socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir).join("revry").join("daemon.sock"),
        None => {
            // SAFETY: `getuid` has no preconditions and cannot fail.
            let uid = unsafe { libc::getuid() };
            PathBuf::from(format!("/tmp/revry-{uid}")).join("daemon.sock")
        }
    }
}

/// Create the parent directory of `socket` with mode 0700. Rejects
/// symlinks, non-directories, and directories owned by another user.
pub fn prepare_socket_dir(socket: &Path) -> io::Result<()> {
    let Some(dir) = socket.parent().filter(|d| !d.as_os_str().is_empty()) else {
        return Ok(());
    };
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{} is not a directory", dir.display()),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        Err(e) => return Err(e),
    }
    // Open without following symlinks so owner check and chmod hit one inode.
    let fd = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    let meta = fd.metadata()?;
    // SAFETY: `getuid` has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    check_dir_owner(meta.uid(), uid, dir)?;
    fd.set_permissions(std::fs::Permissions::from_mode(0o700))
}

fn check_dir_owner(owner_uid: u32, expected_uid: u32, dir: &Path) -> io::Result<()> {
    if owner_uid != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not owned by uid {expected_uid}", dir.display()),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn round_trip() {
        let mut buf = Vec::new();
        for req in [
            Request::Clip,
            Request::Status,
            Request::Pause,
            Request::Resume,
            Request::Shutdown,
            Request::Info,
            Request::Restart,
            Request::Shrink {
                input: PathBuf::from("/tmp/a.mkv"),
                target_mb: 10,
            },
        ] {
            buf.clear();
            write_frame(&mut buf, &req).unwrap();
            let got: Request = read_frame(&mut Cursor::new(&buf)).unwrap();
            assert_eq!(got, req);
        }
        let resp = Response::Status(StatusInfo {
            buffering: true,
            paused: false,
            halted: true,
            buffer_seconds: 30,
            retained_seconds: 12,
            drops: 7,
            hotkey_hint: Some("Bind revry clip".into()),
        });
        buf.clear();
        write_frame(&mut buf, &resp).unwrap();
        let got: Response = read_frame(&mut Cursor::new(&buf)).unwrap();
        assert_eq!(got, resp);
        let info = Response::Info(DaemonInfo {
            gpu: Some("10de:2684".into()),
            vendor: Some(crate::profile::Vendor::Nvidia),
            recommended: None,
            active: None,
            profile_error: Some("none".into()),
            hotkey: HotkeyInfo {
                backend: HotkeyBackend::Portal,
                trigger: Some("Alt+F10".into()),
                hint: None,
            },
        });
        buf.clear();
        write_frame(&mut buf, &info).unwrap();
        assert_eq!(
            read_frame::<_, Response>(&mut Cursor::new(&buf)).unwrap(),
            info
        );
        let clip = Response::Clip(PathBuf::from("/tmp/Revry_x.mkv"));
        buf.clear();
        write_frame(&mut buf, &clip).unwrap();
        assert_eq!(
            read_frame::<_, Response>(&mut Cursor::new(&buf)).unwrap(),
            clip
        );
        let err = Response::Error("boom".into());
        buf.clear();
        write_frame(&mut buf, &err).unwrap();
        assert_eq!(
            read_frame::<_, Response>(&mut Cursor::new(&buf)).unwrap(),
            err
        );
    }

    #[test]
    fn oversize_frame_rejected_on_read() {
        let mut buf = (MAX_FRAME_SIZE + 1).to_le_bytes().to_vec();
        buf.extend_from_slice(&[0; 8]);
        let err = read_frame::<_, Request>(&mut Cursor::new(buf)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn oversize_frame_rejected_on_write() {
        let msg = Response::Error("x".repeat(MAX_FRAME_SIZE as usize + 1));
        let err = write_frame(&mut Vec::new(), &msg).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn truncated_frame_errors() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &Response::Error("hello".into())).unwrap();
        buf.pop();
        let err = read_frame::<_, Response>(&mut Cursor::new(buf)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let err = read_frame::<_, Response>(&mut Cursor::new(vec![1, 0])).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn socket_dir_is_private() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("revry").join("daemon.sock");
        prepare_socket_dir(&sock).unwrap();
        let mode = std::fs::metadata(sock.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn prepare_socket_dir_rejects_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link = tmp.path().join("revry");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = prepare_socket_dir(&link.join("daemon.sock")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn prepare_socket_dir_rejects_foreign_owner() {
        let err = check_dir_owner(9999, 1000, Path::new("/tmp/revry-1000")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(check_dir_owner(1000, 1000, Path::new("/tmp/revry-1000")).is_ok());
    }
}
