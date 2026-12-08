//! Allowlist mode: find running processes by name in `/proc`.

use std::path::Path;

/// True when `pattern` names the process `name`. The compare ignores case
/// and a `.exe` suffix (Wine and Proton games), and uses only the base
/// name of a path.
pub fn name_matches(pattern: &str, name: &str) -> bool {
    fn norm(s: &str) -> String {
        let base = s.trim().rsplit('/').next().unwrap_or("").to_lowercase();
        base.strip_suffix(".exe")
            .map(str::to_string)
            .unwrap_or(base)
    }
    let p = norm(pattern);
    !p.is_empty() && p == norm(name)
}

/// True when any process name matches any allowlist entry.
pub fn any_running<'a>(apps: &[String], names: impl IntoIterator<Item = &'a str>) -> bool {
    names
        .into_iter()
        .any(|n| apps.iter().any(|a| name_matches(a, n)))
}

/// The names of all processes under `proc_root` (normally `/proc`).
///
/// Each process gives its `comm` (cut to 15 bytes by the kernel) and the
/// base name of `argv[0]` from `cmdline`, which holds the full name and
/// the Windows executable name under Wine.
pub fn process_names(proc_root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in entries.flatten() {
        let is_pid = e
            .file_name()
            .to_str()
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if !is_pid {
            continue;
        }
        let dir = e.path();
        if let Ok(comm) = std::fs::read_to_string(dir.join("comm")) {
            out.push(comm.trim_end().to_string());
        }
        if let Ok(cmd) = std::fs::read(dir.join("cmdline"))
            && let Some(arg0) = cmd.split(|&b| b == 0).next().filter(|a| !a.is_empty())
        {
            let arg0 = String::from_utf8_lossy(arg0);
            // Wine paths use backslashes.
            let base = arg0.rsplit(['/', '\\']).next().unwrap_or(&arg0);
            out.push(base.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matcher_rules() {
        assert!(name_matches("cs2", "cs2"));
        assert!(name_matches("CS2", "cs2"));
        assert!(name_matches("eldenring", "eldenring.exe"));
        assert!(name_matches("eldenring.exe", "EldenRing.exe"));
        assert!(name_matches("game", "/opt/game/bin/game"));
        assert!(!name_matches("cs", "cs2"));
        assert!(!name_matches("", "cs2"));
        assert!(!name_matches("  ", ""));
    }

    #[test]
    fn any_running_checks_all() {
        let apps = vec!["dota2".to_string(), "cs2".to_string()];
        assert!(any_running(&apps, ["bash", "cs2"]));
        assert!(!any_running(&apps, ["bash", "steam"]));
        assert!(!any_running(&[], ["cs2"]));
    }

    #[test]
    fn reads_fake_proc() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("123");
        std::fs::create_dir(&p).unwrap();
        std::fs::write(p.join("comm"), "wine64-preload\n").unwrap();
        std::fs::write(
            p.join("cmdline"),
            b"C:\\Games\\EldenRing\\eldenring.exe\0-arg\0",
        )
        .unwrap();
        std::fs::create_dir(tmp.path().join("self")).unwrap();
        let names = process_names(tmp.path());
        assert_eq!(names, vec!["wine64-preload", "eldenring.exe"]);
        let apps = vec!["eldenring".to_string()];
        assert!(any_running(&apps, names.iter().map(String::as_str)));
    }

    #[test]
    fn real_proc_has_this_process() {
        let names = process_names(Path::new("/proc"));
        assert!(!names.is_empty());
    }
}
