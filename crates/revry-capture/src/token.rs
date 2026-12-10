//! Storage of the ScreenCast portal restore token.
//!
//! The restore token is user data. It lets the portal skip the source
//! dialog on the next start. Never log it.
//!
//! The portal accepts a token only from the app ID that got it. The file
//! thus keeps the app ID too:
//!
//! ```text
//! app-id=dev.revry.Revry
//! <token>
//! ```
//!
//! An old file has only the token line. Its app ID is not known, so the
//! token is tried once and replaced by the next start.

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

const APP_ID_KEY: &str = "app-id=";

/// Reads the token stored for `app_id`. Returns `None` if the file is
/// missing or empty, or if it holds the token of an other app ID.
pub fn load_restore_token(path: &Path, app_id: &str) -> Option<String> {
    parse(&fs::read_to_string(path).ok()?, app_id)
}

fn parse(text: &str, app_id: &str) -> Option<String> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let token = match first.strip_prefix(APP_ID_KEY) {
        Some(id) if id == app_id => lines.next()?,
        Some(id) => {
            log::info!("portal: the stored restore token is for app ID {id:?}, not {app_id:?}");
            return None;
        }
        // The old format: the token only.
        None => first,
    };
    Some(token.to_string())
}

/// Writes the token of `app_id` with mode 0600. Creates the parent
/// directory.
pub fn save_restore_token(path: &Path, app_id: &str, token: &str) -> io::Result<()> {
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
    file.write_all(format!("{APP_ID_KEY}{app_id}\n{}\n", token.trim()).as_bytes())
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
        assert_eq!(load_restore_token(&path, ID), None);
        save_restore_token(&path, ID, "abc\n").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "app-id=dev.revry.Revry\nabc\n"
        );
        assert_eq!(load_restore_token(&path, ID).as_deref(), Some("abc"));
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        clear_restore_token(&path).unwrap();
        clear_restore_token(&path).unwrap();
        assert_eq!(load_restore_token(&path, ID), None);
    }

    const ID: &str = "dev.revry.Revry";

    #[test]
    fn token_of_an_other_app_id_is_dropped() {
        assert_eq!(
            parse("app-id=dev.revry.Revry\nt1\n", ID).as_deref(),
            Some("t1")
        );
        assert_eq!(parse("app-id=\nt1\n", ID), None);
        assert_eq!(parse("app-id=\nt1\n", "").as_deref(), Some("t1"));
        assert_eq!(parse("app-id=other.App\nt1", ID), None);
        // An app ID line with no token.
        assert_eq!(parse("app-id=dev.revry.Revry\n", ID), None);
    }

    #[test]
    fn old_plain_token_file_is_read() {
        assert_eq!(parse("t0\n", ID).as_deref(), Some("t0"));
        assert_eq!(parse("  t0  ", "").as_deref(), Some("t0"));
        assert_eq!(parse("\n \n", ID), None);
    }
}
