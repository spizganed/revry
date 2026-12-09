//! Thumbnails and durations. FFmpeg runs on the GPUI background executor,
//! off the UI thread. PNG thumbnails are cached under
//! `$XDG_CACHE_HOME/revry/thumbs`.

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::library::{Clip, fnv, path_hash};
use crate::media;
use crate::tokens::size::THUMB_PX;

/// Clips that make thumbnails at the same time. Two keep the UI process
/// light while a large library loads.
pub const WORKERS: usize = 2;

/// Facts about one clip that need FFmpeg.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipMeta {
    pub path: PathBuf,
    pub duration: Option<Duration>,
    /// The PNG, or why it could not be made.
    pub thumb: Result<PathBuf, String>,
}

/// Cache folder: `$XDG_CACHE_HOME/revry/thumbs`, else
/// `$HOME/.cache/revry/thumbs`.
pub fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("revry")
        .join("thumbs")
}

/// Cache file of a clip. A changed file (size or time) gets a new name.
pub fn cache_path(dir: &Path, clip: &Clip) -> PathBuf {
    let nanos = clip
        .modified
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut key = fnv(&clip.bytes.to_le_bytes(), path_hash(&clip.path));
    key = fnv(&nanos.to_le_bytes(), key);
    dir.join(format!("{key:016x}.png"))
}

/// Cache files of the timeline strip of a clip: `strip/<key>_<n>.png`,
/// with the key of `cache_path`.
pub fn strip_paths(dir: &Path, clip: &Clip, count: usize) -> Vec<PathBuf> {
    let one = cache_path(dir, clip);
    let key = one
        .file_stem()
        .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
    (0..count)
        .map(|n| dir.join("strip").join(format!("{key}_{n:02}.png")))
        .collect()
}

/// Read the duration and make (or reuse) the thumbnail. It blocks.
pub fn make_meta(dir: &Path, clip: &Clip) -> ClipMeta {
    let duration = media::probe_duration(&clip.path);
    let out = cache_path(dir, clip);
    let thumb = if out.exists() {
        Ok(out)
    } else {
        media::thumbnail(&clip.path, &out, THUMB_PX)
            .map(|()| out)
            .map_err(|e| e.0)
    };
    ClipMeta {
        path: clip.path.clone(),
        duration,
        thumb,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn cache_key_changes_with_the_file() {
        let clip = Clip {
            path: "/c/a.mkv".into(),
            title: "a".into(),
            bytes: 10,
            modified: SystemTime::UNIX_EPOCH + Duration::from_secs(5),
        };
        let dir = Path::new("/cache");
        let a = cache_path(dir, &clip);
        assert_eq!(a, cache_path(dir, &clip));
        let bigger = Clip {
            bytes: 11,
            ..clip.clone()
        };
        assert_ne!(a, cache_path(dir, &bigger));
        let newer = Clip {
            modified: SystemTime::UNIX_EPOCH + Duration::from_secs(6),
            ..clip
        };
        assert_ne!(a, cache_path(dir, &newer));
        let strip = strip_paths(dir, &bigger, 3);
        assert_eq!(strip.len(), 3);
        assert!(strip[2].starts_with("/cache/strip"));
        assert!(strip[2].to_string_lossy().ends_with("_02.png"));
    }
}
