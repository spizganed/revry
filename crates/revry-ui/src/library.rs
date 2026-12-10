//! Clip library: scan the clip folder and format clip details.
//!
//! The daemon writes `Revry_YYYY-MM-DD_HH-MM-SS[_N].<ext>` and Shrink writes
//! `<stem>_<N>mb.mp4`. Save in the editor writes `<stem>_edit[_N].<ext>`.
//! The UI also lists other video files in the folder.
//! Nothing in a clip marks it as a game or a desktop recording, so the
//! library has no Games and Desktop filters.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// File extensions that the library lists.
const EXTENSIONS: [&str; 4] = ["mkv", "mp4", "webm", "mov"];

/// One clip file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clip {
    pub path: PathBuf,
    pub title: String,
    pub bytes: u64,
    pub modified: SystemTime,
}

impl Clip {
    /// Stable identity for element IDs and caches.
    pub fn id(&self) -> u64 {
        path_hash(&self.path)
    }
}

/// FNV-1a hash of a path. Stable across runs (unlike `DefaultHasher`).
pub fn path_hash(path: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    fnv(path.as_os_str().as_bytes(), 0xcbf2_9ce4_8422_2325)
}

/// FNV-1a over `bytes`, from `seed`.
pub fn fnv(bytes: &[u8], seed: u64) -> u64 {
    bytes.iter().fold(seed, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Why a scan failed.
#[derive(Debug)]
pub enum ScanError {
    /// The folder does not exist yet. The daemon makes it on the first save.
    Missing(PathBuf),
    Io(PathBuf, std::io::Error),
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(p) => write!(f, "{} does not exist", p.display()),
            Self::Io(p, e) => write!(f, "cannot read {}: {e}", p.display()),
        }
    }
}

/// List the clips in `dir`, newest first. Empty files (a save that is in
/// progress) and hidden files are skipped.
pub fn scan(dir: &Path) -> Result<Vec<Clip>, ScanError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ScanError::Missing(dir.to_path_buf()));
        }
        Err(e) => return Err(ScanError::Io(dir.to_path_buf(), e)),
    };
    let mut clips: Vec<Clip> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if name.starts_with('.') {
                return None;
            }
            let ext = path.extension()?.to_str()?.to_ascii_lowercase();
            if !EXTENSIONS.contains(&ext.as_str()) {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() || meta.len() == 0 {
                return None;
            }
            let stem = path.file_stem()?.to_str()?;
            Some(Clip {
                title: title_for(stem),
                bytes: meta.len(),
                modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                path,
            })
        })
        .collect();
    // Same time: the later name first, so daemon names stay in time order.
    clips.sort_by(|a, b| b.modified.cmp(&a.modified).then(b.path.cmp(&a.path)));
    Ok(clips)
}

/// How the clip list is ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SortKey {
    /// Newest first.
    #[default]
    Date,
    /// A to Z.
    Name,
    /// Largest first.
    Size,
    /// Longest first. A clip with no known length goes last.
    Length,
}

impl SortKey {
    pub const ALL: [Self; 4] = [Self::Date, Self::Name, Self::Size, Self::Length];

    pub fn label(self) -> &'static str {
        match self {
            Self::Date => "Date",
            Self::Name => "Name",
            Self::Size => "Size",
            Self::Length => "Length",
        }
    }

    pub fn tooltip(self) -> &'static str {
        match self {
            Self::Date => "Newest first",
            Self::Name => "A to Z",
            Self::Size => "Largest first",
            Self::Length => "Longest first",
        }
    }
}

/// Indices into `clips` (newest first) that match `query`, in the order of
/// `key`. The query is a case-insensitive part of the title.
pub fn arrange(
    clips: &[Clip],
    key: SortKey,
    query: &str,
    duration: impl Fn(&Clip) -> Option<Duration>,
) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    let mut shown: Vec<usize> = (0..clips.len())
        .filter(|&ix| query.is_empty() || clips[ix].title.to_lowercase().contains(&query))
        .collect();
    // The sort is stable: equal clips keep the newest-first order.
    match key {
        SortKey::Date => {}
        SortKey::Name => shown.sort_by_cached_key(|&ix| clips[ix].title.to_lowercase()),
        SortKey::Size => shown.sort_by_key(|&ix| std::cmp::Reverse(clips[ix].bytes)),
        SortKey::Length => shown.sort_by_key(|&ix| std::cmp::Reverse(duration(&clips[ix]))),
    }
    shown
}

/// The path that a rename of `path` to the file stem `name` makes. The
/// folder and the extension stay. An error says what to change.
pub fn rename_target(path: &Path, name: &str) -> Result<PathBuf, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Enter a name.".into());
    }
    if name.contains(['/', '\0']) {
        return Err("A name cannot contain a slash.".into());
    }
    if name.starts_with('.') {
        return Err("A name cannot start with a dot.".into());
    }
    let mut file = name.to_string();
    if let Some(ext) = path.extension() {
        file.push('.');
        file.push_str(&ext.to_string_lossy());
    }
    if file.len() > 255 {
        return Err("That name is too long.".into());
    }
    let target = path.with_file_name(file);
    if target != path && target.symlink_metadata().is_ok() {
        return Err("A file with that name exists. Pick another name.".into());
    }
    Ok(target)
}

/// The display title of a clip file stem. A daemon name becomes
/// "Replay HH:MM:SS"; the date is in the detail line. Other names stay.
pub fn title_for(stem: &str) -> String {
    let Some(rest) = stem.strip_prefix("Revry_") else {
        return stem.to_string();
    };
    // rest: YYYY-MM-DD_HH-MM-SS, then optional `_N`, `_<N>mb` and `_edit`.
    let mut parts = rest.split('_');
    let (Some(date), Some(time)) = (parts.next(), parts.next()) else {
        return stem.to_string();
    };
    let time_ok = time.len() == 8 && time.split('-').all(|t| t.len() == 2);
    if date.len() != 10 || !time_ok {
        return stem.to_string();
    }
    let mut title = format!("Replay {}", time.replace('-', ":"));
    for part in parts {
        if let Some(mb) = part.strip_suffix("mb").filter(|n| n.parse::<u32>().is_ok()) {
            title.push_str(&format!(", shrunk to {mb} MB"));
        } else if part == "edit" {
            title.push_str(", edited");
        } else if part.parse::<u32>().is_ok() {
            title.push_str(&format!(" ({part})"));
        } else {
            return stem.to_string();
        }
    }
    title
}

/// `m:ss`, or `h:mm:ss` from one hour.
pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Timecode with hundredths: `mm:ss.cc`, or `h:mm:ss.cc` from one hour.
pub fn format_timecode(d: Duration) -> String {
    let cs = d.as_millis() / 10;
    let (h, m, s, c) = (cs / 360_000, (cs / 6000) % 60, (cs / 100) % 60, cs % 100);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}.{c:02}")
    } else {
        format!("{m:02}:{s:02}.{c:02}")
    }
}

/// Decimal size: `812 KB`, `48.2 MB`, `1.30 GB`.
pub fn format_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b < 1e6 {
        format!("{:.0} KB", (b / 1e3).max(1.0))
    } else if b < 1e9 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.2} GB", b / 1e9)
    }
}

/// Local date `YYYY-MM-DD`.
pub fn format_date(t: SystemTime) -> String {
    jiff::Timestamp::try_from(t)
        .map(|ts| {
            ts.to_zoned(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_default()
}

/// The mono detail line of a row: duration, size, date.
pub fn detail_line(clip: &Clip, duration: Option<Duration>) -> String {
    let duration = duration.map_or_else(|| "-:--".to_string(), format_duration);
    format!(
        "{duration}  {}  {}",
        format_size(clip.bytes),
        format_date(clip.modified)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles() {
        assert_eq!(title_for("Revry_2026-12-09_14-03-22"), "Replay 14:03:22");
        assert_eq!(
            title_for("Revry_2026-12-09_14-03-22_2"),
            "Replay 14:03:22 (2)"
        );
        assert_eq!(
            title_for("Revry_2026-12-09_14-03-22_10mb"),
            "Replay 14:03:22, shrunk to 10 MB"
        );
        assert_eq!(
            title_for("Revry_2026-12-09_14-03-22_edit_2"),
            "Replay 14:03:22, edited (2)"
        );
        assert_eq!(title_for("my boss fight"), "my boss fight");
        assert_eq!(title_for("Revry_notes"), "Revry_notes");
        assert_eq!(
            title_for("Revry_2026-12-09_14-03-22_x"),
            "Revry_2026-12-09_14-03-22_x"
        );
    }

    #[test]
    fn formats() {
        assert_eq!(format_duration(Duration::from_secs(5)), "0:05");
        assert_eq!(format_duration(Duration::from_secs(3725)), "1:02:05");
        assert_eq!(format_timecode(Duration::from_millis(62_345)), "01:02.34");
        assert_eq!(
            format_timecode(Duration::from_millis(3_600_000)),
            "1:00:00.00"
        );
        assert_eq!(format_size(120), "1 KB");
        assert_eq!(format_size(48_210_000), "48.2 MB");
        assert_eq!(format_size(1_300_000_000), "1.30 GB");
    }

    #[test]
    fn scan_lists_videos_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, bytes: &[u8], age: u64| {
            let p = dir.path().join(name);
            std::fs::write(&p, bytes).unwrap();
            let t = SystemTime::now() - Duration::from_secs(age);
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        write("Revry_2026-12-09_14-03-22.mkv", b"x", 100);
        write("Revry_2026-12-09_14-05-00.mkv", b"x", 10);
        write("other.MP4", b"x", 50);
        write("empty.mkv", b"", 1);
        write(".hidden.mkv", b"x", 1);
        write("notes.txt", b"x", 1);
        let clips = scan(dir.path()).unwrap();
        let titles: Vec<_> = clips.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, ["Replay 14:05:00", "other", "Replay 14:03:22"]);
        assert!(matches!(
            scan(&dir.path().join("nope")),
            Err(ScanError::Missing(_))
        ));
    }

    fn clip_of(title: &str, bytes: u64, age: u64) -> Clip {
        Clip {
            path: format!("/c/{title}.mkv").into(),
            title: title.into(),
            bytes,
            modified: SystemTime::UNIX_EPOCH + Duration::from_secs(1000 - age),
        }
    }

    #[test]
    fn arrange_sorts_and_filters() {
        let clips = [
            clip_of("Zed", 10, 0),
            clip_of("alpha", 30, 1),
            clip_of("Beta fight", 20, 2),
        ];
        let len = |c: &Clip| match c.title.as_str() {
            "Zed" => Some(Duration::from_secs(5)),
            "alpha" => None,
            _ => Some(Duration::from_secs(50)),
        };
        assert_eq!(arrange(&clips, SortKey::Date, "", len), [0, 1, 2]);
        assert_eq!(arrange(&clips, SortKey::Name, "", len), [1, 2, 0]);
        assert_eq!(arrange(&clips, SortKey::Size, "", len), [1, 2, 0]);
        assert_eq!(arrange(&clips, SortKey::Length, "", len), [2, 0, 1]);
        assert_eq!(arrange(&clips, SortKey::Date, " FIGHT ", len), [2]);
        assert!(arrange(&clips, SortKey::Date, "nope", len).is_empty());
    }

    #[test]
    fn rename_rules() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mkv");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(dir.path().join("b.mkv"), b"x").unwrap();
        assert_eq!(
            rename_target(&a, " boss fight ").unwrap(),
            dir.path().join("boss fight.mkv")
        );
        assert_eq!(rename_target(&a, "a").unwrap(), a);
        assert!(rename_target(&a, "").is_err());
        assert!(rename_target(&a, "  ").is_err());
        assert!(rename_target(&a, "x/y").is_err());
        assert!(rename_target(&a, ".hidden").is_err());
        assert!(rename_target(&a, "b").unwrap_err().contains("exists"));
        assert!(rename_target(&a, &"n".repeat(300)).is_err());
    }

    #[test]
    fn hash_is_stable() {
        assert_eq!(path_hash(Path::new("/a")), path_hash(Path::new("/a")));
        assert_ne!(path_hash(Path::new("/a")), path_hash(Path::new("/b")));
    }
}
