//! The running apps that the "Pick a running app" list shows.
//!
//! The scan reads `/proc` (a root path, so tests use a fixture tree). The
//! name that the list stores is the name that the daemon matches: the base
//! name of `argv[0]` (Wine paths too), else `comm`. The daemon ignores case
//! and `.exe`, so the list drops `.exe`.
//!
//! Sources, in order:
//! 1. Steam games: a process tree under Steam's `reaper` (`SteamLaunch AppId=<id>`),
//!    a process with `SteamAppId` / `SteamGameId` in `/proc/<pid>/environ`, or a
//!    process whose `/proc/<pid>/exe` or command line sits under
//!    `steamapps/common/<installdir>`. The title comes from `appmanifest_<id>.acf`
//!    and the icon from Steam's `appcache/librarycache`.
//!    The game process is the helper-free descendant with the most CPU time.
//! 2. Wine and Proton programs outside Steam: a process named `*.exe`.
//! 3. Desktop apps: a process that a `.desktop` file names (`Exec`,
//!    `StartupWMClass` or the file name). Gives the title and the icon.
//! 4. Apps that play sound now (PipeWire, see `pwapps`).
//!
//! Not done: Lutris and Heroic (the library is an SQLite file or an
//! unstable JSON), the GPU load (NVIDIA has no `drm-engine` fdinfo and a
//! total since start flags every browser).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::pwapps::AudioApp;

/// One app of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningApp {
    /// What the allowlist stores (no `.exe`).
    pub name: String,
    /// What the user reads.
    pub title: String,
    pub icon: Option<PathBuf>,
    /// A Steam game or a Wine program.
    pub game: bool,
    /// The app plays sound now.
    pub sound: bool,
}

/// Where the scan reads. `system()` has the real paths.
#[derive(Debug, Clone)]
pub struct ScanRoots {
    pub proc: PathBuf,
    pub home: PathBuf,
    /// Folders with `applications/`, `icons/` and `pixmaps/` inside.
    pub data_dirs: Vec<PathBuf>,
}

impl ScanRoots {
    pub fn system() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let mut data_dirs = Vec::new();
        data_dirs.push(
            std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(".local/share")),
        );
        data_dirs.push(home.join(".local/share/flatpak/exports/share"));
        data_dirs.push("/var/lib/flatpak/exports/share".into());
        let xdg = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
        let xdg = if xdg.is_empty() {
            "/usr/local/share:/usr/share".to_string()
        } else {
            xdg
        };
        data_dirs.extend(xdg.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
        Self {
            proc: "/proc".into(),
            home,
            data_dirs,
        }
    }
}

#[derive(Debug, Clone)]
struct Proc {
    pid: u32,
    ppid: u32,
    comm: String,
    args: Vec<String>,
    exe: Option<PathBuf>,
    steam_app_id: Option<String>,
    /// User and system CPU time, in clock ticks.
    ticks: u64,
}

impl Proc {
    /// The name that the daemon matches: base of `argv[0]`, else `comm`.
    /// Electron and Chromium put the whole command line into `argv[0]`, so
    /// a name without a Windows path ends at the first space.
    fn name(&self) -> String {
        let arg0 = self.args.first().map(String::as_str).unwrap_or("");
        let arg0 = if arg0.contains('\\') {
            arg0
        } else {
            arg0.split_whitespace().next().unwrap_or("")
        };
        let base = arg0.rsplit(['/', '\\']).next().filter(|b| !b.is_empty());
        base.unwrap_or(&self.comm).trim().to_string()
    }
}

/// Lower case, no `.exe`: the daemon's compare.
fn norm(name: &str) -> String {
    let l = name.trim().to_lowercase();
    l.strip_suffix(".exe").map(str::to_string).unwrap_or(l)
}

fn strip_exe(name: &str) -> String {
    match name.len().checked_sub(4) {
        Some(n) if name.is_char_boundary(n) && name[n..].eq_ignore_ascii_case(".exe") => {
            name[..n].to_string()
        }
        _ => name.to_string(),
    }
}

fn read_procs(root: &Path) -> HashMap<u32, Proc> {
    let mut out = HashMap::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return out;
    };
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let dir = e.path();
        let Ok(cmd) = std::fs::read(dir.join("cmdline")) else {
            continue;
        };
        // Kernel threads and zombies have an empty cmdline.
        let args: Vec<String> = cmd
            .split(|&b| b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        if args.is_empty() {
            continue;
        }
        let comm = std::fs::read_to_string(dir.join("comm"))
            .map(|c| c.trim_end().to_string())
            .unwrap_or_default();
        let (ppid, ticks) = std::fs::read_to_string(dir.join("stat"))
            .ok()
            .and_then(|s| parse_stat(&s))
            .unwrap_or((0, 0));
        let exe = std::fs::read_link(dir.join("exe")).ok();
        let steam_app_id = std::fs::read(dir.join("environ"))
            .ok()
            .and_then(|raw| environ_app_id(&raw));
        out.insert(
            pid,
            Proc {
                pid,
                ppid,
                comm,
                args,
                exe,
                steam_app_id,
                ticks,
            },
        );
    }
    out
}

/// `(ppid, utime + stime)` of a `/proc/<pid>/stat` line. The name field
/// can hold spaces and brackets, so the parse starts after the last `)`.
fn parse_stat(stat: &str) -> Option<(u32, u64)> {
    let rest = stat.get(stat.rfind(')')? + 1..)?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ppid = f.get(1)?.parse().ok()?;
    let ticks = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    Some((ppid, ticks))
}

fn is_valid_app_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && id != "0"
}

/// The Steam app ID from `/proc/<pid>/environ` (`SteamAppId` or `SteamGameId`).
fn environ_app_id(raw: &[u8]) -> Option<String> {
    let mut game_id = None;
    for entry in raw.split(|&b| b == 0) {
        let Ok(s) = std::str::from_utf8(entry) else {
            continue;
        };
        if let Some(v) = s.strip_prefix("SteamAppId=") {
            if is_valid_app_id(v) {
                return Some(v.to_string());
            }
        } else if game_id.is_none()
            && let Some(v) = s.strip_prefix("SteamGameId=")
            && is_valid_app_id(v)
        {
            game_id = Some(v.to_string());
        }
    }
    game_id
}

/// The id of `SteamLaunch AppId=<id>` in a reaper command line.
fn reaper_app_id(p: &Proc) -> Option<String> {
    if p.name() != "reaper" {
        return None;
    }
    let pos = p.args.iter().position(|a| a == "SteamLaunch")?;
    let id = p.args.get(pos + 1)?.strip_prefix("AppId=")?;
    is_valid_app_id(id).then(|| id.to_string())
}

/// Helpers that run beside a game: runtime, Wine and crash tools.
fn is_helper(name: &str) -> bool {
    let n = norm(name);
    const EXACT: &[&str] = &[
        "reaper",
        "bwrap",
        "sh",
        "bash",
        "steam",
        "steamwebhelper",
        "wine",
        "wine64",
        "wine-preloader",
        "wine64-preloader",
        "wineserver",
        "winedevice",
        "winedbg",
        "wineboot",
        "winemenubuilder",
        "services",
        "explorer",
        "plugplay",
        "svchost",
        "rpcss",
        "conhost",
        "tabtip",
        "rundll32",
        "cmd",
        "start",
        "gamemoded",
        "gamescope",
        "proton",
        "xalia",
    ];
    EXACT.contains(&n.as_str())
        || n.starts_with("pv-")
        || n.starts_with("pressure-vessel")
        || n.starts_with("srt-")
        || n.starts_with("python")
        || n.starts_with("steam-")
        || n.contains("crash")
}

/// Existing Steam installation roots under `home`.
fn steam_roots(home: &Path) -> Vec<PathBuf> {
    [
        home.join(".local/share/Steam"),
        home.join(".steam/steam"),
        home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
    ]
    .into_iter()
    .filter(|p| p.is_dir())
    .collect()
}

/// Steam library folders: the Steam roots and the `path` lines of
/// `libraryfolders.vdf`.
fn steam_libraries(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut libs: Vec<PathBuf> = Vec::new();
    for root in roots {
        let apps = root.join("steamapps");
        if !apps.is_dir() {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(apps.join("libraryfolders.vdf")) {
            for line in text.lines() {
                if let Some((k, v)) = vdf_pair(line)
                    && k == "path"
                {
                    let lib = PathBuf::from(v).join("steamapps");
                    if !libs.contains(&lib) {
                        libs.push(lib);
                    }
                }
            }
        }
        if !libs.contains(&apps) {
            libs.push(apps);
        }
    }
    libs
}

/// `"key"  "value"` on one line (the Valve text format).
fn vdf_pair(line: &str) -> Option<(String, String)> {
    let mut parts = line.split('"');
    parts.next()?;
    let key = parts.next()?;
    parts.next()?;
    let value = parts.next()?;
    Some((key.to_string(), value.replace("\\\\", "\\")))
}

/// Parsed `appmanifest_<id>.acf` data across all Steam libraries.
#[derive(Debug, Default)]
struct SteamLibrary {
    titles: HashMap<String, String>,
    by_installdir: HashMap<String, String>,
}

impl SteamLibrary {
    fn load(libs: &[PathBuf]) -> Self {
        let mut out = Self::default();
        for lib in libs {
            let Ok(entries) = std::fs::read_dir(lib) else {
                continue;
            };
            let mut files: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("appmanifest_") && n.ends_with(".acf"))
                })
                .collect();
            files.sort();
            for path in files {
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let Some(id) = stem.strip_prefix("appmanifest_") else {
                    continue;
                };
                if !is_valid_app_id(id) {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let (mut name, mut installdir) = (None, None);
                for (k, v) in text.lines().filter_map(vdf_pair) {
                    if v.is_empty() {
                        continue;
                    }
                    if k == "name" && name.is_none() {
                        name = Some(v);
                    } else if k == "installdir" && installdir.is_none() {
                        installdir = Some(v);
                    }
                    if name.is_some() && installdir.is_some() {
                        break;
                    }
                }
                if let Some(name) = name {
                    out.titles.entry(id.to_string()).or_insert(name);
                }
                if let Some(dir) = installdir {
                    out.by_installdir
                        .entry(dir.to_lowercase())
                        .or_insert_with(|| id.to_string());
                }
            }
        }
        out
    }

    fn title(&self, id: &str) -> Option<String> {
        self.titles.get(id).cloned()
    }

    /// Match a process whose exe or command line sits under
    /// `steamapps/common/<installdir>/`.
    fn path_app_id(&self, p: &Proc) -> Option<String> {
        if self.by_installdir.is_empty() {
            return None;
        }
        let exe = p.exe.as_ref().map(|e| e.to_string_lossy());
        exe.as_deref()
            .into_iter()
            .chain(p.args.iter().map(String::as_str))
            .find_map(|raw| {
                let dir = steamapps_common_dir(raw)?;
                self.by_installdir.get(&dir.to_lowercase()).cloned()
            })
    }
}

/// Extract `<dir>` from `.../steamapps/common/<dir>/...` (POSIX or Wine paths).
fn steamapps_common_dir(path: &str) -> Option<String> {
    let normalized = path.replace('\\', "/");
    let lower = normalized.to_lowercase();
    let marker = "/steamapps/common/";
    let start = lower.find(marker)? + marker.len();
    let rest = normalized.get(start..)?;
    let dir = rest.split('/').next()?;
    (!dir.is_empty()).then(|| dir.to_string())
}

/// Find a Steam game's icon in `appcache/librarycache`. Checks both the
/// nested `<appid>/` layout (hash icon, `icon.*`, header) and the flat
/// `<appid>_icon.jpg` layout.
fn steam_icon(roots: &[PathBuf], id: &str) -> Option<PathBuf> {
    for root in roots {
        let cache = root.join("appcache/librarycache");
        let dir = cache.join(id);
        if dir.is_dir() {
            for name in ["icon.png", "icon.jpg"] {
                let p = dir.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
            if let Ok(entries) = std::fs::read_dir(&dir) {
                let mut hashes: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_file()
                            && p.extension().and_then(|x| x.to_str()).is_some_and(|x| {
                                x.eq_ignore_ascii_case("jpg") || x.eq_ignore_ascii_case("png")
                            })
                            && p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| {
                                s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
                            })
                    })
                    .collect();
                hashes.sort();
                if let Some(p) = hashes.into_iter().next() {
                    return Some(p);
                }
            }
            for name in [
                "logo.png",
                "header.jpg",
                "library_600x900.jpg",
                "library_capsule.jpg",
            ] {
                let p = dir.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        for suffix in ["_icon.jpg", "_icon.png", "_logo.png", "_header.jpg"] {
            let p = cache.join(format!("{id}{suffix}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
struct Desktop {
    title: String,
    icon: Option<String>,
}

/// The `.desktop` files, by the lower case names that a process can have.
/// The first file wins, so the user's own folder beats the system.
fn desktop_index(data_dirs: &[PathBuf]) -> HashMap<String, Desktop> {
    let mut map: HashMap<String, Desktop> = HashMap::new();
    for dir in data_dirs {
        let Ok(entries) = std::fs::read_dir(dir.join("applications")) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "desktop"))
            .collect();
        files.sort();
        for path in files {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Some((desktop, keys)) = parse_desktop(&text, &path) else {
                continue;
            };
            for k in keys {
                map.entry(k).or_insert_with(|| desktop.clone());
            }
        }
    }
    map
}

fn parse_desktop(text: &str, path: &Path) -> Option<(Desktop, Vec<String>)> {
    let (mut name, mut exec, mut icon, mut wm) = (None, None, None, None);
    let (mut app, mut hidden) = (false, false);
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        let Some((k, v)) = line.split_once('=').filter(|_| in_entry) else {
            continue;
        };
        match k {
            "Name" => name = Some(v.to_string()),
            "Exec" => exec = Some(v.to_string()),
            "Icon" => icon = Some(v.to_string()),
            "StartupWMClass" => wm = Some(v.to_string()),
            "Type" => app = v == "Application",
            "NoDisplay" | "Hidden" => hidden |= v == "true",
            _ => {}
        }
    }
    // A Steam game shortcut starts `steam`. It must not own the key `steam`.
    if !app || hidden || exec.as_deref().is_some_and(|e| e.contains("steam://")) {
        return None;
    }
    let mut keys = Vec::new();
    if let Some(bin) = exec.as_deref().and_then(exec_binary) {
        keys.push(bin);
    }
    if let Some(w) = wm {
        keys.push(w.to_lowercase());
    }
    let stem = path.file_stem()?.to_str()?.to_lowercase();
    keys.push(stem.rsplit('.').next().unwrap_or(&stem).to_string());
    keys.push(stem);
    keys.retain(|k| !k.is_empty());
    Some((Desktop { title: name?, icon }, keys))
}

/// The program of an `Exec` line, lower case. Skips `env A=b`; a Flatpak
/// line gives `--command=` or the last part of the app id.
fn exec_binary(exec: &str) -> Option<String> {
    let mut tokens = exec
        .split_whitespace()
        .map(|t| t.trim_matches('"'))
        .skip_while(|t| *t == "env" || (t.contains('=') && !t.starts_with('-')));
    let first = tokens.next()?;
    let base = first.rsplit('/').next()?.to_lowercase();
    if base != "flatpak" {
        return Some(base);
    }
    let rest: Vec<&str> = tokens.collect();
    if let Some(c) = rest.iter().find_map(|t| t.strip_prefix("--command=")) {
        return Some(c.rsplit('/').next()?.to_lowercase());
    }
    let id = rest.iter().find(|t| !t.starts_with('-') && **t != "run")?;
    Some(id.rsplit('.').next()?.to_lowercase())
}

/// Find an icon file: an absolute path, else the hicolor theme (48 and
/// 64 px first, then any size, then scalable), else pixmaps.
fn find_icon(data_dirs: &[PathBuf], icon: &str) -> Option<PathBuf> {
    if icon.starts_with('/') {
        return Path::new(icon).is_file().then(|| icon.into());
    }
    const SIZES: [&str; 6] = ["48x48", "64x64", "128x128", "256x256", "32x32", "512x512"];
    for dir in data_dirs {
        let theme = dir.join("icons/hicolor");
        let png = |size: &str| theme.join(size).join("apps").join(format!("{icon}.png"));
        if let Some(p) = SIZES.iter().map(|s| png(s)).find(|p| p.is_file()) {
            return Some(p);
        }
        if let Ok(sizes) = std::fs::read_dir(&theme) {
            let mut sizes: Vec<_> = sizes.flatten().map(|e| e.file_name()).collect();
            sizes.sort();
            let any = sizes.iter().filter_map(|s| s.to_str()).find_map(|s| {
                let p = png(s);
                p.is_file().then_some(p)
            });
            if any.is_some() {
                return any;
            }
        }
        let svg = theme.join("scalable/apps").join(format!("{icon}.svg"));
        if svg.is_file() {
            return Some(svg);
        }
        for ext in ["png", "svg"] {
            let p = dir.join("pixmaps").join(format!("{icon}.{ext}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// Scan for running apps. `audio` is the PipeWire list (empty when
/// PipeWire is not there).
pub fn scan(roots: &ScanRoots, audio: &[AudioApp]) -> Vec<RunningApp> {
    let procs = read_procs(&roots.proc);
    let mut out: Vec<RunningApp> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let sound_of = |name: &str, title: &str| {
        audio.iter().any(|a| {
            a.binary.as_deref().is_some_and(|b| norm(b) == norm(name))
                || norm(&a.name) == norm(title)
        })
    };
    let mut push = |out: &mut Vec<RunningApp>, app: RunningApp| {
        if !app.name.is_empty() && seen.insert(norm(&app.name)) {
            out.push(app);
        }
    };

    // 1. Steam games: reaper ancestor, SteamAppId/SteamGameId environ, or steamapps path.
    let sroots = steam_roots(&roots.home);
    let libs = steam_libraries(&sroots);
    let steam = SteamLibrary::load(&libs);
    let mut groups: HashMap<String, Vec<(&Proc, usize)>> = HashMap::new();
    let mut in_steam: HashSet<u32> = HashSet::new();
    for p in procs.values() {
        let mut matched: Option<(String, usize)> = None;
        let (mut cur, mut depth) = (p.ppid, 0);
        while let Some(parent) = procs.get(&cur) {
            depth += 1;
            if let Some(id) = reaper_app_id(parent) {
                matched = Some((id, depth));
                break;
            }
            if depth > 64 || parent.ppid == cur {
                break;
            }
            cur = parent.ppid;
        }
        if matched.is_none() {
            matched = p
                .steam_app_id
                .clone()
                .or_else(|| steam.path_app_id(p))
                .map(|id| (id, 0));
        }
        if let Some((id, depth)) = matched {
            groups.entry(id).or_default().push((p, depth));
            in_steam.insert(p.pid);
        }
    }
    let mut ids: Vec<&String> = groups.keys().collect();
    ids.sort();
    for id in ids {
        let best = groups[id]
            .iter()
            .filter(|(p, _)| !is_helper(&p.name()))
            .max_by_key(|(p, depth)| (p.ticks, *depth, p.pid));
        let Some((p, _)) = best else { continue };
        let name = strip_exe(&p.name());
        let title = steam.title(id).unwrap_or_else(|| name.clone());
        let icon = steam_icon(&sroots, id);
        let sound = sound_of(&name, &title);
        push(
            &mut out,
            RunningApp {
                name,
                title,
                icon,
                game: true,
                sound,
            },
        );
    }

    // 2 and 3. Wine programs and desktop apps.
    let index = desktop_index(&roots.data_dirs);
    let mut rest: Vec<&Proc> = procs
        .values()
        .filter(|p| !in_steam.contains(&p.pid))
        .collect();
    rest.sort_by_key(|p| p.pid);
    for p in rest {
        let name = p.name();
        let lower = norm(&name);
        if lower.is_empty() || lower.starts_with("revry") {
            continue;
        }
        let is_exe = name.to_lowercase().ends_with(".exe");
        if is_exe && !is_helper(&name) {
            let name = strip_exe(&name);
            let sound = sound_of(&name, &name);
            push(
                &mut out,
                RunningApp {
                    title: name.clone(),
                    name,
                    icon: None,
                    game: true,
                    sound,
                },
            );
        } else if let Some(d) = index
            .get(&lower)
            .or_else(|| index.get(&p.comm.to_lowercase()))
        {
            let sound = sound_of(&name, &d.title);
            push(
                &mut out,
                RunningApp {
                    icon: d
                        .icon
                        .as_deref()
                        .and_then(|i| find_icon(&roots.data_dirs, i)),
                    title: d.title.clone(),
                    name,
                    game: false,
                    sound,
                },
            );
        }
    }

    // 4. Apps that play sound and have no entry yet.
    for a in audio {
        if let Some(bin) = a.binary.as_deref().filter(|b| !b.trim().is_empty()) {
            let bin = bin.rsplit('/').next().unwrap_or(bin);
            let name = strip_exe(bin);
            let icon = index
                .get(&norm(&name))
                .and_then(|d| d.icon.as_deref())
                .and_then(|i| find_icon(&roots.data_dirs, i));
            push(
                &mut out,
                RunningApp {
                    name,
                    title: a.name.clone(),
                    icon,
                    game: false,
                    sound: true,
                },
            );
        }
    }

    // Games first, then apps with sound, then the rest; by title.
    out.sort_by_key(|a| (!a.game, !a.sound, a.title.to_lowercase()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pwapps::Route;
    use revry_audio::Track;

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn roots(&self) -> ScanRoots {
            ScanRoots {
                proc: self.dir.path().join("proc"),
                home: self.dir.path().join("home"),
                data_dirs: vec![self.dir.path().join("share")],
            }
        }

        fn write(&self, rel: &str, text: &str) {
            let p = self.dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }

        fn proc(&self, pid: u32, ppid: u32, comm: &str, args: &[&str], ticks: u64) {
            let dir = format!("proc/{pid}");
            self.write(&format!("{dir}/comm"), &format!("{comm}\n"));
            self.write(&format!("{dir}/cmdline"), &(args.join("\0") + "\0"));
            self.write(
                &format!("{dir}/stat"),
                &format!("{pid} ({comm}) S {ppid} 1 1 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 1 0 1 0 0"),
            );
        }

        fn environ(&self, pid: u32, vars: &[&str]) {
            self.write(&format!("proc/{pid}/environ"), &(vars.join("\0") + "\0"));
        }

        fn exe_link(&self, pid: u32, target: &Path) {
            let p = self.dir.path().join(format!("proc/{pid}/exe"));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, p).unwrap();
        }
    }

    fn names(apps: &[RunningApp]) -> Vec<&str> {
        apps.iter().map(|a| a.name.as_str()).collect()
    }

    #[test]
    fn stat_with_odd_names() {
        assert_eq!(
            parse_stat("12 (a) b) S 7 1 1 0 -1 0 0 0 0 0 30 12 0 0 20 0"),
            Some((7, 42))
        );
        assert_eq!(parse_stat("garbage"), None);
    }

    #[test]
    fn steam_game_gets_its_manifest_name() {
        let f = Fixture::new();
        f.write(
            "home/.steam/steam/steamapps/libraryfolders.vdf",
            "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"/nonexistent\"\n\t}\n}\n",
        );
        f.write(
            "home/.steam/steam/steamapps/appmanifest_730.acf",
            "\"AppState\"\n{\n\t\"appid\"\t\t\"730\"\n\t\"name\"\t\t\"Counter-Strike 2\"\n}\n",
        );
        f.proc(10, 1, "steam", &["/usr/lib/steam/steam"], 5);
        f.proc(
            20,
            10,
            "reaper",
            &["reaper", "SteamLaunch", "AppId=730", "--", "/x/proton"],
            1,
        );
        f.proc(21, 20, "python3", &["python3", "/x/proton", "run"], 50);
        f.proc(22, 21, "pv-adverb", &["pv-adverb", "--"], 90);
        f.proc(23, 22, "wineserver", &["wineserver"], 70);
        f.proc(24, 22, "cs2.exe", &["Z:\\games\\cs2.exe", "-novid"], 900);
        f.proc(25, 24, "UnityCrashHandl", &["UnityCrashHandler64.exe"], 999);
        let apps = scan(&f.roots(), &[]);
        assert_eq!(
            apps,
            [RunningApp {
                name: "cs2".into(),
                title: "Counter-Strike 2".into(),
                icon: None,
                game: true,
                sound: false,
            }]
        );
    }

    #[test]
    fn steam_game_without_manifest_uses_the_process_name() {
        let f = Fixture::new();
        f.proc(
            20,
            1,
            "reaper",
            &["reaper", "SteamLaunch", "AppId=5", "--"],
            1,
        );
        f.proc(21, 20, "hl2_linux", &["/g/hl2_linux", "-game"], 10);
        let apps = scan(&f.roots(), &[]);
        assert_eq!(names(&apps), ["hl2_linux"]);
        assert_eq!(apps[0].title, "hl2_linux");
        // AppId 0 is not a game.
        f.proc(
            30,
            1,
            "reaper",
            &["reaper", "SteamLaunch", "AppId=0", "--"],
            1,
        );
        f.proc(31, 30, "other", &["/g/other"], 10);
        assert_eq!(names(&scan(&f.roots(), &[])), ["hl2_linux"]);
    }

    #[test]
    fn wine_exe_outside_steam_is_a_game_without_exe() {
        let f = Fixture::new();
        f.proc(5, 1, "game.exe", &["C:\\Games\\Cool Game\\Game.EXE"], 3);
        f.proc(
            6,
            1,
            "explorer.exe",
            &["C:\\windows\\system32\\explorer.exe"],
            3,
        );
        f.proc(7, 1, "wineserver", &["/usr/bin/wineserver"], 3);
        let apps = scan(&f.roots(), &[]);
        assert_eq!(names(&apps), ["Game"]);
        assert!(apps[0].game);
    }

    #[test]
    fn desktop_files_give_title_icon_and_filter_the_rest() {
        let f = Fixture::new();
        f.write(
            "share/applications/firefox.desktop",
            "[Desktop Entry]\nType=Application\nName=Firefox\nName[de]=Feuerfuchs\nExec=env MOZ=1 /usr/lib/firefox/firefox %u\nIcon=firefox\n",
        );
        f.write(
            "share/applications/hidden.desktop",
            "[Desktop Entry]\nType=Application\nName=Hidden\nExec=hidden\nNoDisplay=true\n",
        );
        f.write(
            "share/applications/org.gnome.Files.desktop",
            "[Desktop Entry]\nType=Application\nName=Files\nExec=nautilus --new-window\nIcon=/nonexistent.png\n\n[Desktop Action x]\nName=No\n",
        );
        f.write(
            "share/applications/app.desktop",
            "[Desktop Entry]\nType=Application\nName=Flat\nExec=flatpak run --branch=stable --command=flatapp org.x.Flat\n",
        );
        f.write("share/icons/hicolor/256x256/apps/firefox.png", "x");
        f.write("share/icons/hicolor/48x48/apps/firefox.png", "x");
        f.proc(1, 0, "systemd", &["/sbin/init"], 1);
        f.proc(2, 1, "bash", &["-bash"], 1);
        f.proc(
            3,
            1,
            "firefox",
            &["/usr/lib/firefox/firefox", "-new-tab"],
            1,
        );
        f.proc(
            4,
            1,
            "Isolated Web Co",
            &["/usr/lib/firefox/firefox", "-isolated"],
            1,
        );
        f.proc(5, 1, "nautilus", &["nautilus"], 1);
        f.proc(6, 1, "hidden", &["hidden"], 1);
        f.proc(7, 1, "flatapp", &["/app/bin/flatapp"], 1);
        f.proc(8, 1, "revry-ui", &["revry-ui"], 1);
        f.proc(9, 0, "kworker", &[], 0);
        f.write(
            "share/applications/zgame.desktop",
            "[Desktop Entry]\nType=Application\nName=Some Game\nExec=steam steam://rungameid/1\n",
        );
        f.write(
            "share/applications/steam.desktop",
            "[Desktop Entry]\nType=Application\nName=Steam\nExec=/usr/bin/steam %U\n",
        );
        f.proc(
            10,
            1,
            "Discord",
            &["Discord --type=zygote --no-zygote-sandbox"],
            1,
        );
        f.proc(11, 1, "steam", &["/usr/lib/steam/steam"], 1);
        let apps = scan(&f.roots(), &[]);
        // Grouped by name; sorted by title.
        assert_eq!(names(&apps), ["nautilus", "firefox", "flatapp", "steam"]);
        assert_eq!(apps[3].title, "Steam");
        let ff = apps.iter().find(|a| a.name == "firefox").unwrap();
        assert_eq!(ff.title, "Firefox");
        assert_eq!(
            ff.icon.as_deref(),
            Some(
                f.dir
                    .path()
                    .join("share/icons/hicolor/48x48/apps/firefox.png")
                    .as_path()
            )
        );
        assert!(!ff.game);
        // An absolute icon path that does not exist gives no icon.
        assert_eq!(
            apps.iter().find(|a| a.name == "nautilus").unwrap().icon,
            None
        );
    }

    #[test]
    fn exec_lines() {
        assert_eq!(exec_binary("/usr/bin/Foo %U").as_deref(), Some("foo"));
        assert_eq!(exec_binary("env A=1 B=2 bar --x").as_deref(), Some("bar"));
        assert_eq!(
            exec_binary("flatpak run --command=baz org.a.B @@u").as_deref(),
            Some("baz")
        );
        assert_eq!(
            exec_binary("flatpak run --branch=stable org.a.Slack").as_deref(),
            Some("slack")
        );
    }

    #[test]
    fn icon_falls_back_to_any_size_then_svg_then_pixmaps() {
        let f = Fixture::new();
        let dirs = f.roots().data_dirs;
        f.write("share/icons/hicolor/16x16/apps/a.png", "x");
        f.write("share/icons/hicolor/scalable/apps/b.svg", "x");
        f.write("share/pixmaps/c.png", "x");
        let d = f.dir.path().join("share");
        assert_eq!(
            find_icon(&dirs, "a"),
            Some(d.join("icons/hicolor/16x16/apps/a.png"))
        );
        assert_eq!(
            find_icon(&dirs, "b"),
            Some(d.join("icons/hicolor/scalable/apps/b.svg"))
        );
        assert_eq!(find_icon(&dirs, "c"), Some(d.join("pixmaps/c.png")));
        assert_eq!(find_icon(&dirs, "none"), None);
    }

    #[test]
    fn sound_marks_and_sorting() {
        let f = Fixture::new();
        f.write(
            "share/applications/a.desktop",
            "[Desktop Entry]\nType=Application\nName=Zed\nExec=zed\n",
        );
        f.write(
            "share/applications/b.desktop",
            "[Desktop Entry]\nType=Application\nName=Alpha\nExec=alpha\n",
        );
        f.write(
            "share/applications/c.desktop",
            "[Desktop Entry]\nType=Application\nName=Music\nExec=music\n",
        );
        f.proc(1, 0, "zed", &["zed"], 1);
        f.proc(2, 0, "alpha", &["alpha"], 1);
        f.proc(3, 0, "music", &["/usr/bin/music"], 1);
        f.proc(4, 0, "b.exe", &["B.exe"], 1);
        f.proc(5, 0, "mpv", &["mpv"], 1);
        let audio = [
            AudioApp {
                name: "Music".into(),
                binary: Some("music".into()),
                route: Route::Track(Track::Background),
            },
            AudioApp {
                name: "mpv Media Player".into(),
                binary: Some("mpv".into()),
                route: Route::Track(Track::Background),
            },
        ];
        let apps = scan(&f.roots(), &audio);
        // Game, then sound (by title: mpv, Music), then silent (Alpha, Zed).
        assert_eq!(names(&apps), ["B", "mpv", "music", "alpha", "zed"]);
        assert!(apps[1].sound && apps[2].sound && !apps[3].sound);
        assert_eq!(apps[1].title, "mpv Media Player");
    }

    #[test]
    fn steam_launcher_matches_environ_and_secondary_library_with_nested_icon() {
        let f = Fixture::new();
        let extra = f.dir.path().join("extra-steam");
        f.write(
            "home/.local/share/Steam/steamapps/libraryfolders.vdf",
            &format!(
                "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n}}\n",
                extra.display()
            ),
        );
        f.write(
            "extra-steam/steamapps/appmanifest_230410.acf",
            "\"AppState\"\n{\n\t\"appid\"\t\t\"230410\"\n\t\"name\"\t\t\"Warframe\"\n\t\"installdir\"\t\t\"Warframe\"\n}\n",
        );
        let hash_icon = "home/.local/share/Steam/appcache/librarycache/230410/6b0312cda02f5f777efa2f3318c307ff9acafbb5.jpg";
        f.write(hash_icon, "jpg");
        f.write(
            "home/.local/share/Steam/appcache/librarycache/230410/header.jpg",
            "jpg",
        );
        // Detached launcher (ppid = 1, no reaper ancestor), identified by SteamAppId.
        f.proc(50, 1, "Launcher.exe", &["C:\\Tools\\Launcher.exe"], 40);
        f.environ(50, &["HOME=/home/u", "SteamAppId=230410"]);

        // Second game identified only by SteamGameId, with flat librarycache icon.
        f.write(
            "extra-steam/steamapps/appmanifest_730.acf",
            "\"AppState\"\n{\n\t\"appid\"\t\t\"730\"\n\t\"name\"\t\t\"Counter-Strike 2\"\n\t\"installdir\"\t\t\"Counter-Strike Global Offensive\"\n}\n",
        );
        let flat_icon = "home/.local/share/Steam/appcache/librarycache/730_icon.jpg";
        f.write(flat_icon, "jpg");
        f.proc(51, 1, "cs2", &["/opt/cs2"], 30);
        f.environ(51, &["SteamGameId=730"]);

        let apps = scan(&f.roots(), &[]);
        assert_eq!(apps.len(), 2);
        let cs2 = apps.iter().find(|a| a.name == "cs2").unwrap();
        assert_eq!(cs2.title, "Counter-Strike 2");
        assert_eq!(
            cs2.icon.as_deref(),
            Some(f.dir.path().join(flat_icon).as_path())
        );
        let wf = apps.iter().find(|a| a.name == "Launcher").unwrap();
        assert_eq!(wf.title, "Warframe");
        assert!(wf.game);
        assert_eq!(
            wf.icon.as_deref(),
            Some(f.dir.path().join(hash_icon).as_path())
        );
    }

    #[test]
    fn steam_game_matches_steamapps_path_in_cmdline_and_exe() {
        let f = Fixture::new();
        f.write(
            "home/.local/share/Steam/steamapps/appmanifest_230410.acf",
            "\"AppState\"\n{\n\t\"appid\"\t\t\"230410\"\n\t\"name\"\t\t\"Warframe\"\n\t\"installdir\"\t\t\"Warframe\"\n}\n",
        );
        f.write(
            "home/.local/share/Steam/steamapps/appmanifest_570.acf",
            "\"AppState\"\n{\n\t\"appid\"\t\t\"570\"\n\t\"name\"\t\t\"Dota 2\"\n\t\"installdir\"\t\t\"dota 2 beta\"\n}\n",
        );
        // Wine cmdline path without reaper or environ.
        f.proc(
            60,
            1,
            "Launcher.exe",
            &["Z:\\mnt\\games\\SteamLibrary\\steamapps\\common\\Warframe\\Tools\\Launcher.exe"],
            20,
        );
        // Native /proc/<pid>/exe symlink without reaper or environ.
        f.proc(61, 1, "dota2", &["dota2"], 20);
        let target = f
            .dir
            .path()
            .join("home/.local/share/Steam/steamapps/common/dota 2 beta/game/bin/dota2");
        f.exe_link(61, &target);

        let apps = scan(&f.roots(), &[]);
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].title, "Dota 2");
        assert_eq!(apps[0].name, "dota2");
        assert!(apps[0].game);
        assert_eq!(apps[1].title, "Warframe");
        assert_eq!(apps[1].name, "Launcher");
        assert!(apps[1].game);
    }
}
