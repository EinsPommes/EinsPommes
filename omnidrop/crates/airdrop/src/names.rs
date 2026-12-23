//! Turning file names chosen by a remote device into names that are safe to create here.

use std::path::{Path, PathBuf};

/// Converts an archive member's path to a relative path that stays inside the target folder.
/// The result is empty for the archive root itself. Returns `None` for paths that would leave it.
pub fn safe_relative(raw: &[u8]) -> Option<PathBuf> {
    let raw = String::from_utf8_lossy(raw);
    if raw.starts_with('/') {
        return None;
    }
    let mut out = PathBuf::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            part => out.push(safe_component(part)),
        }
    }
    Some(out)
}

fn safe_component(part: &str) -> String {
    let mut name: String = part
        .chars()
        .map(|c| {
            let forbidden = c.is_control() || (cfg!(windows) && r#"\:*?"<>|"#.contains(c));
            if forbidden { '_' } else { c }
        })
        .collect();
    if cfg!(windows) {
        // Windows drops trailing dots and spaces, and reserves device names with any extension.
        let kept = name.trim_end_matches(['.', ' ']).len();
        name.truncate(kept);
        let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let numbered = |prefix: &str| {
            stem.strip_prefix(prefix).is_some_and(|n| n.chars().count() == 1 && n != "0")
        };
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL");
        if name.is_empty() || reserved || numbered("COM") || numbered("LPT") {
            name.insert(0, '_');
        }
    }
    name
}

/// Finds a name in `dir` that is not taken: `photo.jpg`, then `photo (2).jpg`, and so on.
pub fn unused_path(dir: &Path, name: &Path) -> PathBuf {
    let taken = |p: &Path| p.symlink_metadata().is_ok();
    let first = dir.join(name);
    if !taken(&first) {
        return first;
    }
    let stem = name.file_stem().unwrap_or_default().to_string_lossy();
    let ext = name.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2u32..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !taken(p))
        .expect("some number is unused")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_paths_inside_the_target() {
        let safe = |s: &str| safe_relative(s.as_bytes());
        assert_eq!(safe("./a.txt"), Some("a.txt".into()));
        assert_eq!(safe("./dir//./b"), Some("dir/b".into()));
        assert_eq!(safe("."), Some("".into()));
        assert_eq!(safe("../a"), None);
        assert_eq!(safe("./a/../../b"), None);
        assert_eq!(safe("/etc/passwd"), None);
        assert_eq!(safe("a\u{1b}[31m\n"), Some("a_[31m_".into()));
    }

    #[test]
    fn numbers_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "").unwrap();
        std::fs::write(dir.path().join("a (2).txt"), "").unwrap();
        let path = unused_path(dir.path(), Path::new("a.txt"));
        assert_eq!(path, dir.path().join("a (3).txt"));
    }
}
