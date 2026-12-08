//! Storage of the ScreenCast portal restore token.
//!
//! The restore token is user data. It lets the portal skip the source
//! dialog on the next start. Never log it.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const FILE_NAME: &str = "screencast-restore-token";

/// Returns `$XDG_CONFIG_HOME/revry/screencast-restore-token`, or
/// `$HOME/.config/revry/...` if `XDG_CONFIG_HOME` is unset or relative.
pub fn restore_token_path() -> Option<PathBuf> {
    token_path_from(
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

fn token_path_from(xdg: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    let base = match xdg {
        Some(p) if p.is_absolute() => p,
        _ => home.filter(|h| h.is_absolute())?.join(".config"),
    };
    Some(base.join("revry").join(FILE_NAME))
}

/// Reads a stored token. Returns `None` if the file is missing or empty.
pub fn load_restore_token(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let token = text.trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// Writes the token with mode 0600. Creates the parent directory.
pub fn save_restore_token(path: &Path, token: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // The mode applies only on create. Fix an old file too.
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(token.as_bytes())
}

/// Removes a stored token. A missing file is not an error.
pub fn clear_restore_token(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_prefers_absolute_xdg() {
        let p = token_path_from(Some("/x".into()), Some("/home/u".into())).unwrap();
        assert_eq!(p, PathBuf::from("/x/revry/screencast-restore-token"));
        let p = token_path_from(Some("rel".into()), Some("/home/u".into())).unwrap();
        assert_eq!(
            p,
            PathBuf::from("/home/u/.config/revry/screencast-restore-token")
        );
        assert_eq!(token_path_from(None, None), None);
    }

    #[test]
    fn save_load_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("revry").join(FILE_NAME);
        assert_eq!(load_restore_token(&path), None);
        save_restore_token(&path, "abc\n").unwrap();
        assert_eq!(load_restore_token(&path).as_deref(), Some("abc"));
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        clear_restore_token(&path).unwrap();
        clear_restore_token(&path).unwrap();
        assert_eq!(load_restore_token(&path), None);
    }
}
