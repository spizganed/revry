//! Update check and self-update.
//!
//! The check reads the latest GitHub release. It sends no data about the
//! user: the request has only the app name and version in the User-Agent.
//! A self-managed install (AppImage or tarball) can download the release,
//! verify it against `SHA256SUMS` of the same release and replace itself.
//! Every other install only gets a note on how to update.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

/// The GitHub API root of the repository.
pub const API: &str = "https://api.github.com/repos/spizganed/revry";
/// The version of this build.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Seconds between two automatic checks.
pub const CHECK_EVERY: u64 = 24 * 60 * 60;
/// The checksum file of a release.
pub const SUMS: &str = "SHA256SUMS";
/// The binaries of the tarball. The install replaces them as a set.
pub const BINARIES: [&str; 3] = ["revry-daemon", "revry-ui", "revry"];
/// A file of the tarball that no package or build tree has next to the
/// binaries.
const TARBALL_MARK: &str = "revry-daemon.service";
/// No release file is bigger than this.
const MAX_DOWNLOAD: u64 = 1 << 30;

/// What the app does about updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateMode {
    /// Download and install a new release.
    Auto,
    /// Check and tell.
    #[default]
    Notify,
    /// Never check by itself.
    Off,
}

impl UpdateMode {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Notify, Self::Off];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Install updates automatically",
            Self::Notify => "Only tell me",
            Self::Off => "Never check",
        }
    }
}

/// How this copy of Revry was installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    /// The `.AppImage` file.
    AppImage(PathBuf),
    Flatpak,
    /// A deb, rpm or distro package: root owns the files.
    Package,
    /// The release tarball, unpacked in a folder that the user owns.
    Tarball(PathBuf),
    /// Anything else: a build tree, `cargo install`.
    Other,
}

/// The facts that decide the install kind.
#[derive(Debug, Clone, Default)]
pub struct Probe {
    /// The `APPIMAGE` variable.
    pub appimage: Option<PathBuf>,
    /// `FLATPAK_ID` is set or `/.flatpak-info` exists.
    pub flatpak: bool,
    pub exe_dir: PathBuf,
    /// The user can write in the folder of the executable.
    pub dir_writable: bool,
    /// The unit file of the tarball is next to the executable.
    pub tarball_mark: bool,
}

impl Probe {
    pub fn here() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        let dir_writable = std::ffi::CString::new(exe_dir.as_os_str().as_encoded_bytes())
            // SAFETY: `access` reads the NUL-terminated path only.
            .is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK) } == 0);
        Self {
            appimage: std::env::var_os("APPIMAGE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            flatpak: std::env::var_os("FLATPAK_ID").is_some()
                || Path::new("/.flatpak-info").exists(),
            tarball_mark: exe_dir.join(TARBALL_MARK).is_file(),
            exe_dir,
            dir_writable,
        }
    }
}

impl InstallKind {
    pub fn detect(p: &Probe) -> Self {
        if let Some(path) = &p.appimage {
            return Self::AppImage(path.clone());
        }
        if p.flatpak {
            return Self::Flatpak;
        }
        match (p.dir_writable, p.tarball_mark) {
            (true, true) => Self::Tarball(p.exe_dir.clone()),
            (true, false) => Self::Other,
            (false, _) => Self::Package,
        }
    }

    pub fn detect_here() -> Self {
        Self::detect(&Probe::here())
    }

    /// True when the app can replace itself.
    pub fn can_self_update(&self) -> bool {
        matches!(self, Self::AppImage(_) | Self::Tarball(_))
    }

    /// What to tell the user when the app cannot replace itself.
    pub fn how_to_update(&self) -> Option<&'static str> {
        match self {
            Self::AppImage(_) | Self::Tarball(_) => None,
            Self::Flatpak => Some("Update with Flathub or your software center."),
            Self::Package => Some("Update with your package manager."),
            Self::Other => Some("Update the way you installed Revry."),
        }
    }

    /// The program that starts the new UI after an update.
    pub fn restart_program(&self) -> Option<PathBuf> {
        match self {
            Self::AppImage(path) => Some(path.clone()),
            Self::Tarball(dir) => Some(dir.join("revry-ui")),
            _ => None,
        }
    }

    /// The name of the release file that this install needs.
    fn asset_name(&self, version: &str) -> Option<String> {
        match self {
            Self::AppImage(_) => Some(format!("Revry-{version}-x86_64.AppImage")),
            Self::Tarball(_) => Some(format!("revry-{version}-x86_64-linux.tar.gz")),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Ident {
    Num(u64),
    Word(String),
}

/// A semantic version. Build metadata does not count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    core: [u64; 3],
    pre: Vec<Ident>,
}

impl Version {
    /// Parse `1.2.3`, `v1.2.3` and `1.2.3-rc.1`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_start_matches('v');
        if text.contains(['/', '\\', '\0']) || text.contains("..") {
            return None;
        }
        let text = text.split('+').next()?;
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut parts = core.split('.');
        let mut nums = [0u64; 3];
        for n in &mut nums {
            *n = parts.next()?.parse().ok()?;
        }
        if parts.next().is_some() {
            return None;
        }
        let pre = match pre {
            None => Vec::new(),
            Some("") => return None,
            Some(p) => p
                .split('.')
                .map(|id| match id.parse::<u64>() {
                    Ok(n) => Ident::Num(n),
                    Err(_) => Ident::Word(id.to_string()),
                })
                .collect(),
        };
        Some(Self { core: nums, pre })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering::*;
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Equal,
                // A release is newer than its prereleases.
                (true, false) => Greater,
                (false, true) => Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub url: String,
}

/// A published release that is newer than this build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// Without the leading `v`.
    pub version: String,
    /// The release notes, as the author wrote them.
    pub notes: String,
    /// The release page.
    pub page: String,
    pub assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct RawAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Deserialize)]
struct RawRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    body: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<RawAsset>,
}

/// The newest release that is newer than `current`. A prerelease counts
/// only when `current` is a prerelease too.
fn pick(raw: Vec<RawRelease>, current: &Version) -> Option<Release> {
    raw.into_iter()
        .filter(|r| !r.draft)
        .filter_map(|r| Some((Version::parse(&r.tag_name)?, r)))
        .filter(|(v, r)| (!r.prerelease && !v.is_prerelease()) || current.is_prerelease())
        .filter(|(v, _)| v > current)
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, r)| Release {
            version: r.tag_name.trim_start_matches('v').to_string(),
            notes: r.body.unwrap_or_default(),
            page: r.html_url,
            assets: r
                .assets
                .into_iter()
                .map(|a| Asset {
                    name: a.name,
                    url: a.browser_download_url,
                })
                .collect(),
        })
}

/// Release notes as plain text, cut to `max` characters.
pub fn plain_notes(body: &str, max: usize) -> String {
    let lines: Vec<String> = body
        .lines()
        .map(|l| {
            l.trim()
                .trim_start_matches('#')
                .replace(['*', '`'], "")
                .trim()
                .to_string()
        })
        .collect();
    let text = lines.join("\n");
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{}...", cut.trim_end())
}

/// True when 24 h passed since the last check. A clock that went back
/// also counts as due.
pub fn due(last_check: u64, now: u64) -> bool {
    last_check > now || now - last_check >= CHECK_EVERY
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The two files of `release` that an install needs.
fn plan<'a>(kind: &InstallKind, release: &'a Release) -> Result<(&'a Asset, &'a Asset), String> {
    let name = kind
        .asset_name(&release.version)
        .ok_or("This install cannot update itself.")?;
    let find = |wanted: &str| release.assets.iter().find(|a| a.name == wanted);
    let file = find(&name).ok_or_else(|| format!("The release has no file {name}."))?;
    let sums = find(SUMS).ok_or_else(|| format!("The release has no {SUMS}. Not installing."))?;
    Ok((file, sums))
}

/// The hash of `name` in the text of a `SHA256SUMS` file.
pub fn parse_sums(text: &str, name: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (hash, file) = line.split_once(char::is_whitespace)?;
        let file = file.trim().trim_start_matches('*');
        (file == name && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

// ring has no post-quantum key exchange, which rustls flags as deprecated.
// The classic exchange is enough for the GitHub API.
#[allow(deprecated)]
fn agent() -> Agent {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    let config = Agent::config_builder()
        .tls_config(tls)
        .user_agent(format!("revry/{VERSION}"))
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(20 * 60)))
        .build();
    Agent::new_with_config(config)
}

fn get(url: &str, limit: u64) -> Result<impl Read, String> {
    let resp = agent()
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("Cannot reach {}: {e}", host(url)))?;
    Ok(resp.into_body().into_with_config().limit(limit).reader())
}

fn host(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .and_then(|r| r.split('/').next())
        .unwrap_or(url)
}

/// Ask `api` for a release newer than `current`.
pub fn check(api: &str, current: &str) -> Result<Option<Release>, String> {
    let current = Version::parse(current).ok_or("This build has no valid version.")?;
    let (url, list) = if current.is_prerelease() {
        (format!("{api}/releases?per_page=10"), true)
    } else {
        (format!("{api}/releases/latest"), false)
    };
    let mut text = String::new();
    get(&url, 4 << 20)?
        .read_to_string(&mut text)
        .map_err(|e| format!("Cannot read the release list: {e}"))?;
    let bad = |e: serde_json::Error| format!("The release list is not valid: {e}");
    let raw: Vec<RawRelease> = if list {
        serde_json::from_str(&text).map_err(bad)?
    } else {
        vec![serde_json::from_str(&text).map_err(bad)?]
    };
    Ok(pick(raw, &current))
}

/// Download `url` into `dest` and return the SHA-256 of the bytes.
fn download(url: &str, dest: &Path) -> Result<String, String> {
    let mut body = get(url, MAX_DOWNLOAD)?;
    let io = |e: std::io::Error| format!("Cannot write {}: {e}", dest.display());
    let mut file = File::create(dest).map_err(io)?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = body
            .read(&mut buf)
            .map_err(|e| format!("The download stopped: {e}"))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(io)?;
    }
    file.sync_all().map_err(io)?;
    Ok(hash
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn make_executable(path: &Path) -> Result<(), String> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("Cannot set the mode of {}: {e}", path.display()))
}

fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

/// Download `release`, verify it and replace this install. The new files
/// take effect at the next start. On any error the old install stays as it
/// was.
pub fn install(kind: &InstallKind, release: &Release) -> Result<(), String> {
    let (file, sums) = plan(kind, release)?;
    let mut text = String::new();
    get(&sums.url, 1 << 20)?
        .read_to_string(&mut text)
        .map_err(|e| format!("Cannot read {SUMS}: {e}"))?;
    let expected = parse_sums(&text, &file.name).ok_or_else(|| {
        format!(
            "{SUMS} has no valid entry for {}. Not installing.",
            file.name
        )
    })?;
    let dir = match kind {
        InstallKind::AppImage(path) => path.parent().map(Path::to_path_buf),
        InstallKind::Tarball(dir) => Some(dir.clone()),
        _ => None,
    }
    .ok_or("This install cannot update itself.")?;
    let stage = create_stage_dir(&dir)?;
    let result = stage_and_swap(kind, file, &expected, &dir, &stage);
    let _ = fs::remove_dir_all(&stage);
    result
}

fn create_stage_dir(dir: &Path) -> Result<PathBuf, String> {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stage = dir.join(format!(".revry-update-{pid}-{seq}"));
        match fs::create_dir(&stage) {
            Ok(()) => return Ok(stage),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Cannot write in {}: {e}", dir.display())),
        }
    }
    Err(format!(
        "Cannot create update staging dir in {}",
        dir.display()
    ))
}

fn is_single_component(name: &str) -> bool {
    let mut comps = Path::new(name).components();
    matches!(
        (comps.next(), comps.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

fn stage_and_swap(
    kind: &InstallKind,
    file: &Asset,
    expected: &str,
    dir: &Path,
    stage: &Path,
) -> Result<(), String> {
    if !is_single_component(&file.name) {
        return Err(format!("Invalid asset name: {}", file.name));
    }
    let part = stage.join(&file.name);
    let got = download(&file.url, &part)?;
    if got != expected {
        return Err(format!(
            "The download of {} does not match {SUMS}. Not installing.",
            file.name
        ));
    }
    match kind {
        InstallKind::AppImage(target) => {
            make_executable(&part)?;
            fs::rename(&part, target)
                .map_err(|e| format!("Cannot replace {}: {e}", target.display()))?;
        }
        InstallKind::Tarball(_) => {
            let out = stage.join("new");
            fs::create_dir(&out).map_err(|e| format!("Cannot unpack: {e}"))?;
            let status = Command::new("tar")
                .args(["-xzf"])
                .arg(&part)
                .arg("-C")
                .arg(&out)
                .arg("--no-same-owner")
                .status()
                .map_err(|e| format!("Cannot run tar: {e}"))?;
            if !status.success() {
                return Err("The archive is damaged. Not installing.".into());
            }
            for name in BINARIES {
                let path = out.join(name);
                let is_file = fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
                if !is_file {
                    return Err(format!("The archive has no {name}. Not installing."));
                }
                make_executable(&path)?;
                File::open(&path)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| format!("Cannot write {name}: {e}"))?;
            }
            // Back up existing binaries first and roll back on any failure so
            // a partial rename never leaves mixed versions on disk.
            swap_binaries_with(&out, dir, stage, |src, dst| fs::rename(src, dst))?;
        }
        _ => return Err("This install cannot update itself.".into()),
    }
    sync_dir(dir);
    Ok(())
}

fn swap_binaries_with<F>(out: &Path, dir: &Path, stage: &Path, mut rename: F) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let backup = stage.join("old");
    fs::create_dir(&backup).map_err(|e| format!("Cannot prepare backup: {e}"))?;
    let mut backed_up = Vec::new();
    for name in BINARIES {
        let dst = dir.join(name);
        match fs::rename(&dst, backup.join(name)) {
            Ok(()) => backed_up.push(name),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                for prev in backed_up.into_iter().rev() {
                    let _ = fs::rename(backup.join(prev), dir.join(prev));
                }
                return Err(format!("Cannot replace {name}: {e}"));
            }
        }
    }
    let mut installed = Vec::new();
    for name in BINARIES {
        if let Err(e) = rename(&out.join(name), &dir.join(name)) {
            for prev in installed.into_iter().rev() {
                let _ = fs::remove_file(dir.join(prev));
            }
            for prev in backed_up.into_iter().rev() {
                let _ = fs::rename(backup.join(prev), dir.join(prev));
            }
            return Err(format!("Cannot replace {name}: {e}"));
        }
        installed.push(name);
    }
    Ok(())
}

/// What the app knows about updates. The views read it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Installing(Release),
    /// The new version is on disk. The user restarts to use it.
    Ready(String),
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    fn probe() -> Probe {
        Probe {
            exe_dir: "/opt/revry".into(),
            ..Default::default()
        }
    }

    #[test]
    fn install_kind_is_detected() {
        let appimage = Probe {
            appimage: Some("/home/u/Revry.AppImage".into()),
            dir_writable: false,
            ..probe()
        };
        assert_eq!(
            InstallKind::detect(&appimage),
            InstallKind::AppImage("/home/u/Revry.AppImage".into())
        );
        let flatpak = Probe {
            flatpak: true,
            dir_writable: true,
            ..probe()
        };
        assert_eq!(InstallKind::detect(&flatpak), InstallKind::Flatpak);
        // A package: the user cannot write in the folder.
        assert_eq!(InstallKind::detect(&probe()), InstallKind::Package);
        let tarball = Probe {
            dir_writable: true,
            tarball_mark: true,
            ..probe()
        };
        let kind = InstallKind::detect(&tarball);
        assert_eq!(kind, InstallKind::Tarball("/opt/revry".into()));
        assert!(kind.can_self_update() && kind.how_to_update().is_none());
        // A build tree is writable but not a tarball.
        let build = Probe {
            dir_writable: true,
            ..probe()
        };
        assert_eq!(InstallKind::detect(&build), InstallKind::Other);
        for kind in [
            InstallKind::Flatpak,
            InstallKind::Package,
            InstallKind::Other,
        ] {
            assert!(!kind.can_self_update());
            assert!(kind.how_to_update().is_some());
        }
        assert!(
            InstallKind::Flatpak
                .how_to_update()
                .unwrap()
                .contains("Flathub")
        );
    }

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn versions_compare_like_semver() {
        assert!(v("0.2.0") > v("0.1.9"));
        assert!(v("v1.0.0") > v("0.99.99"));
        assert!(v("0.10.0") > v("0.9.0"));
        assert!(v("1.0.0") > v("1.0.0-rc.1"));
        assert!(v("1.0.0-rc.2") > v("1.0.0-rc.1"));
        assert!(v("1.0.0-rc.10") > v("1.0.0-rc.9"));
        assert!(v("1.0.0-rc.1") > v("1.0.0-rc"));
        assert!(v("1.0.0-rc.1") > v("1.0.0-beta.9"));
        assert_eq!(v("1.0.0+build5"), v("1.0.0"));
        assert!(Version::parse("1.0").is_none());
        assert!(Version::parse("nightly").is_none());
        assert!(Version::parse("1.0.0-").is_none());
    }

    fn raw(tag: &str, prerelease: bool, draft: bool) -> RawRelease {
        RawRelease {
            tag_name: tag.into(),
            draft,
            prerelease,
            body: Some("## New\n- **fast** thing".into()),
            html_url: format!("https://example.test/{tag}"),
            assets: Vec::new(),
        }
    }

    #[test]
    fn newest_release_wins_and_prereleases_need_a_prerelease_build() {
        let list = || {
            vec![
                raw("v0.3.0-rc.1", true, false),
                raw("v0.2.0", false, false),
                raw("v0.9.0", false, true),
                raw("junk", false, false),
            ]
        };
        let stable = pick(list(), &v("0.1.0")).unwrap();
        assert_eq!(stable.version, "0.2.0");
        assert!(pick(list(), &v("0.2.0")).is_none(), "same version");
        assert!(pick(list(), &v("0.3.0")).is_none());
        let pre = pick(list(), &v("0.2.0-rc.1")).unwrap();
        assert_eq!(pre.version, "0.3.0-rc.1");
    }

    #[test]
    fn notes_become_short_plain_text() {
        assert_eq!(plain_notes("## New\n- **fast** `x`", 100), "New\n- fast x");
        let long = "a".repeat(50);
        let cut = plain_notes(&long, 10);
        assert_eq!(cut, format!("{}...", "a".repeat(10)));
    }

    #[test]
    fn checks_are_due_after_24_hours() {
        assert!(due(0, 100_000));
        assert!(!due(1000, 1000 + CHECK_EVERY - 1));
        assert!(due(1000, 1000 + CHECK_EVERY));
        assert!(due(5000, 10), "the clock went back");
    }

    fn release(version: &str, names: &[&str]) -> Release {
        Release {
            version: version.into(),
            notes: String::new(),
            page: String::new(),
            assets: names
                .iter()
                .map(|n| Asset {
                    name: (*n).into(),
                    url: format!("http://x/{n}"),
                })
                .collect(),
        }
    }

    #[test]
    fn the_right_asset_and_the_sums_are_chosen() {
        let r = release(
            "0.2.0",
            &[
                "Revry-0.2.0-x86_64.AppImage",
                "revry-0.2.0-x86_64-linux.tar.gz",
                "revry_0.2.0_amd64.deb",
                SUMS,
            ],
        );
        let appimage = InstallKind::AppImage("/x".into());
        assert_eq!(
            plan(&appimage, &r).unwrap().0.name,
            "Revry-0.2.0-x86_64.AppImage"
        );
        let tarball = InstallKind::Tarball("/x".into());
        assert_eq!(
            plan(&tarball, &r).unwrap().0.name,
            "revry-0.2.0-x86_64-linux.tar.gz"
        );
        let no_sums = release("0.2.0", &["Revry-0.2.0-x86_64.AppImage"]);
        assert!(plan(&appimage, &no_sums).unwrap_err().contains(SUMS));
        let no_file = release("0.2.0", &[SUMS]);
        assert!(plan(&appimage, &no_file).is_err());
        assert!(plan(&InstallKind::Package, &r).is_err());
    }

    #[test]
    fn sums_parse_in_the_sha256sum_format() {
        let h1 = "a".repeat(64);
        let h2 = "B".repeat(64);
        let text = format!("{h1}  one.tar.gz\n{h2} *two.AppImage\nshort  three\n");
        assert_eq!(parse_sums(&text, "one.tar.gz"), Some(h1));
        assert_eq!(parse_sums(&text, "two.AppImage"), Some(h2.to_lowercase()));
        assert_eq!(parse_sums(&text, "three"), None);
        assert_eq!(parse_sums(&text, "four"), None);
    }

    /// A fake host on 127.0.0.1. It answers GET with the body of the route
    /// or 404. It runs until the test process ends.
    fn serve(routes: Vec<(&'static str, Vec<u8>)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { continue };
                let mut line = String::new();
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                let mut header = String::new();
                while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                    header.clear();
                }
                let body = routes.iter().find(|(p, _)| *p == path).map(|(_, b)| b);
                let (status, body) = match body {
                    Some(b) => ("200 OK", b.as_slice()),
                    None => ("404 Not Found", &b""[..]),
                };
                let _ = write!(
                    conn,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = conn.write_all(body);
            }
        });
        base
    }

    fn sha(bytes: &[u8]) -> String {
        ring::digest::digest(&ring::digest::SHA256, bytes)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn latest_json(base: &str, tag: &str) -> String {
        let v = tag.trim_start_matches('v');
        format!(
            r#"{{"tag_name":"{tag}","prerelease":false,"draft":false,"body":"notes","html_url":"{base}/page",
"assets":[
{{"name":"Revry-{v}-x86_64.AppImage","browser_download_url":"{base}/app"}},
{{"name":"revry-{v}-x86_64-linux.tar.gz","browser_download_url":"{base}/tar"}},
{{"name":"SHA256SUMS","browser_download_url":"{base}/sums"}}]}}"#
        )
    }

    #[test]
    fn check_finds_a_newer_release_and_nothing_for_the_same_one() {
        let routes_for = |tag: &str| {
            // The base is not known before `serve`, so the JSON uses a
            // fixed port placeholder that no test downloads from.
            vec![(
                "/releases/latest",
                latest_json("http://127.0.0.1:1", tag).into_bytes(),
            )]
        };
        let base = serve(routes_for("v0.2.0"));
        let r = check(&base, "0.1.0").unwrap().unwrap();
        assert_eq!(r.version, "0.2.0");
        assert_eq!(r.notes, "notes");
        assert_eq!(r.assets.len(), 3);
        assert!(check(&base, "0.2.0").unwrap().is_none());
        assert!(check(&format!("{base}/nope"), "0.1.0").is_err());
    }

    /// A release served by a fake host, with the files of a tarball and an
    /// AppImage and the sums that `sums_for` builds.
    fn fake_release(
        tar: Vec<u8>,
        app: Vec<u8>,
        sums_for: impl Fn(&[u8], &[u8]) -> String,
    ) -> Release {
        let sums = sums_for(&tar, &app).into_bytes();
        let base = serve(vec![("/tar", tar), ("/app", app), ("/sums", sums)]);
        release(
            "0.2.0",
            &[
                "Revry-0.2.0-x86_64.AppImage",
                "revry-0.2.0-x86_64-linux.tar.gz",
                SUMS,
            ],
        )
        .with_base(&base)
    }

    impl Release {
        fn with_base(mut self, base: &str) -> Self {
            for a in &mut self.assets {
                let path = match a.name.as_str() {
                    SUMS => "sums",
                    n if n.ends_with(".AppImage") => "app",
                    _ => "tar",
                };
                a.url = format!("{base}/{path}");
            }
            self
        }
    }

    fn good_sums(tar: &[u8], app: &[u8]) -> String {
        format!(
            "{}  revry-0.2.0-x86_64-linux.tar.gz\n{}  Revry-0.2.0-x86_64.AppImage\n",
            sha(tar),
            sha(app)
        )
    }

    /// A tarball with the three binaries, each holding `tag`.
    fn tarball(tag: &str, with: &[&str]) -> Vec<u8> {
        let src = tempfile::tempdir().unwrap();
        for name in with {
            fs::write(src.path().join(name), format!("{name} {tag}")).unwrap();
        }
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("t.tar.gz");
        let mut cmd = Command::new("tar");
        cmd.arg("-czf")
            .arg(&file)
            .arg("-C")
            .arg(src.path())
            .arg(".");
        assert!(cmd.status().unwrap().success());
        fs::read(file).unwrap()
    }

    #[test]
    fn tarball_install_replaces_the_three_binaries_together() {
        let dir = tempfile::tempdir().unwrap();
        for name in BINARIES {
            fs::write(dir.path().join(name), "old").unwrap();
        }
        let r = fake_release(tarball("new", &BINARIES), b"app".to_vec(), good_sums);
        install(&InstallKind::Tarball(dir.path().into()), &r).unwrap();
        for name in BINARIES {
            let path = dir.path().join(name);
            assert_eq!(fs::read_to_string(&path).unwrap(), format!("{name} new"));
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o111,
                0o111
            );
        }
        assert!(!dir.path().join(".revry-update").exists());
    }

    #[test]
    fn tarball_with_a_missing_binary_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        for name in BINARIES {
            fs::write(dir.path().join(name), "old").unwrap();
        }
        let r = fake_release(
            tarball("new", &["revry", "revry-ui"]),
            b"app".to_vec(),
            good_sums,
        );
        let err = install(&InstallKind::Tarball(dir.path().into()), &r).unwrap_err();
        assert!(err.contains("revry-daemon"), "{err}");
        for name in BINARIES {
            assert_eq!(fs::read_to_string(dir.path().join(name)).unwrap(), "old");
        }
    }

    #[test]
    fn appimage_install_replaces_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Revry.AppImage");
        fs::write(&target, "old").unwrap();
        let r = fake_release(tarball("x", &BINARIES), b"new image".to_vec(), good_sums);
        install(&InstallKind::AppImage(target.clone()), &r).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new image");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o111,
            0o111
        );
    }

    #[test]
    fn a_hash_mismatch_or_missing_sums_refuses_the_install() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Revry.AppImage");
        fs::write(&target, "old").unwrap();
        let kind = InstallKind::AppImage(target.clone());
        // The sums name another content.
        let r = fake_release(vec![], b"new image".to_vec(), |t, _| good_sums(t, b"other"));
        let err = install(&kind, &r).unwrap_err();
        assert!(err.contains("does not match"), "{err}");
        // The sums have no line for the file.
        let r = fake_release(vec![], b"new image".to_vec(), |_, _| "\n".into());
        let err = install(&kind, &r).unwrap_err();
        assert!(err.contains("Not installing"), "{err}");
        // The release has no sums file.
        let mut r = fake_release(vec![], b"new image".to_vec(), good_sums);
        r.assets.retain(|a| a.name != SUMS);
        assert!(install(&kind, &r).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
        assert!(!dir.path().join(".revry-update").exists());
    }

    #[test]
    fn create_stage_dir_is_unique() {
        let dir = tempfile::tempdir().unwrap();
        let first = create_stage_dir(dir.path()).unwrap();
        let second = create_stage_dir(dir.path()).unwrap();
        assert_ne!(first, second);
        assert!(first.is_dir());
        assert!(second.is_dir());
    }

    #[test]
    fn tarball_swap_rolls_back_on_rename_failure() {
        let dir = tempfile::tempdir().unwrap();
        let stage = create_stage_dir(dir.path()).unwrap();
        let out = stage.join("new");
        fs::create_dir(&out).unwrap();
        for name in BINARIES {
            fs::write(dir.path().join(name), format!("{name} old")).unwrap();
            fs::write(out.join(name), format!("{name} new")).unwrap();
        }
        let err = swap_binaries_with(&out, dir.path(), &stage, |src, dst| {
            if dst.file_name().and_then(|s| s.to_str()) == Some("revry-ui") {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "blocked",
                ));
            }
            fs::rename(src, dst)
        })
        .unwrap_err();
        assert!(err.contains("revry-ui"), "{err}");
        for name in BINARIES {
            assert_eq!(
                fs::read_to_string(dir.path().join(name)).unwrap(),
                format!("{name} old")
            );
        }
    }

    #[test]
    fn version_parse_and_asset_reject_path_traversal() {
        assert!(Version::parse("v1.0.0+../../evil").is_none());
        assert!(Version::parse("v1.0.0-a/../../evil").is_none());
        assert!(Version::parse(r"v1.0.0-a\evil").is_none());
        assert!(!is_single_component("../evil"));
        assert!(!is_single_component("sub/evil"));
        assert!(is_single_component("Revry-1.0.0-x86_64.AppImage"));
    }
}
