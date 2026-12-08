//! IPC between `revry-daemon` and its clients.
//!
//! Transport: Unix domain socket. Frame: `u32` little-endian length, then a
//! `postcard` payload.

use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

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
    /// The user cancelled the portal dialog. No capture runs until the
    /// user resumes.
    pub halted: bool,
    /// Seconds of content in the live buffer. 0 when no pipeline runs.
    pub buffer_seconds: u32,
    /// Seconds in the kept buffer of the last pipeline. A clip uses it
    /// while the live buffer is empty. 0 when it is too old.
    pub retained_seconds: u32,
    /// Video frames dropped because the encoder was late, since start.
    pub drops: u64,
}

/// The daemon answer to a `Request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Ok,
    Status(StatusInfo),
    /// The saved clip file.
    Clip(PathBuf),
    /// The shrunk file, next to the input.
    Shrunk(PathBuf),
    Error(String),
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

/// Create the parent directory of `socket` with mode 0700.
pub fn prepare_socket_dir(socket: &Path) -> io::Result<()> {
    let Some(dir) = socket.parent() else {
        return Ok(());
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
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
        });
        buf.clear();
        write_frame(&mut buf, &resp).unwrap();
        let got: Response = read_frame(&mut Cursor::new(&buf)).unwrap();
        assert_eq!(got, resp);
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
}
