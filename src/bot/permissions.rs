
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// Set of agent names whose requests bypass the YAML lookup entirely.
///
/// Built from kage config:
/// - The supervisor agent (`config.routing.supervisor_agent`) when
///   `cross_domain_unrestricted = true`.
/// - The dev agent (`config.dev_agent.name`) when `dev_agent` is set.
///
/// Anything else falls through to the per-agent permissions YAML.
#[derive(Debug, Clone, Default)]
pub struct UnrestrictedAgents(HashSet<String>);

impl UnrestrictedAgents {
    /// Build from raw name list. Empty input → matches no one.
    pub fn from_names<I, S>(names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self(names.into_iter().map(Into::into).collect())
    }

    /// Does this agent get the unrestricted treatment?
    pub fn contains(&self, agent: &str) -> bool {
        self.0.contains(agent)
    }

    /// Snapshot for logs / debug.
    pub fn names(&self) -> Vec<&str> {
        self.0.iter().map(String::as_str).collect()
    }
}

/// True when `path` resolves into `cwd` (or below). Tolerates:
/// - Windows backslashes (path normalised to `/` before comparison).
/// - Mixed absolute / relative paths.
/// - `..` segments that would escape cwd → returns `false`.
///
/// This is the kage-side "cwd internal" rule — when it returns true,
/// the gate should auto-allow without prompting.
pub fn path_inside(path: &str, cwd: &Path) -> bool {
    let normalised = normalise(path);
    let abs = if normalised.is_absolute() {
        normalised
    } else {
        cwd.join(normalised)
    };
    let clean = match clean_path(&abs) {
        Some(p) => p,
        None => return false, // `..` escaped above cwd
    };
    let cwd_clean = match clean_path(cwd) {
        Some(p) => p,
        None => return false,
    };
    clean.starts_with(&cwd_clean)
}

/// Convert a string path into a `PathBuf` with `\` flipped to `/` so
/// the rest of the comparison logic is platform-independent. Strips a
/// leading `./` so `./memory/foo.md` joins cleanly against cwd.
fn normalise(path: &str) -> PathBuf {
    let flipped = path.replace('\\', "/");
    let trimmed = flipped.strip_prefix("./").unwrap_or(&flipped).to_string();
    PathBuf::from(trimmed)
}

/// Resolve `.` / `..` segments without touching the filesystem.
/// Returns `None` if the result escapes the path root (so a path with
/// more `..` than parents is treated as "outside cwd").
fn clean_path(path: &Path) -> Option<PathBuf> {
    let mut stack: Vec<Component> = Vec::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                match stack.last() {
                    Some(Component::Normal(_)) => {
                        stack.pop();
                    }
                    // Already at root / prefix → `..` would escape.
                    _ => return None,
                }
            }
            Component::CurDir => {} // skip `.`
            other => stack.push(other),
        }
    }
    let mut buf = PathBuf::new();
    for c in stack {
        buf.push(c.as_os_str());
    }
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn path_inside_relative_match() {
        let dir = TempDir::new().unwrap();
        assert!(path_inside("./memory/foo.md", dir.path()));
        assert!(path_inside("memory/foo.md", dir.path()));
        assert!(path_inside("./memory/sub/dir/x.md", dir.path()));
    }

    #[test]
    fn path_inside_absolute_match() {
        let dir = TempDir::new().unwrap();
        let abs = dir.path().join("memory").join("foo.md");
        assert!(path_inside(&abs.to_string_lossy(), dir.path()));
    }

    #[test]
    fn path_inside_rejects_outside_absolute() {
        let dir = TempDir::new().unwrap();
        // Some path that's definitely not inside dir.
        let other = std::env::temp_dir().join("some-other-dir-99887766");
        assert!(!path_inside(&other.to_string_lossy(), dir.path()));
    }

    #[test]
    fn path_inside_rejects_parent_escape() {
        let dir = TempDir::new().unwrap();
        assert!(!path_inside("../escape.md", dir.path()));
        assert!(!path_inside("./memory/../../escape.md", dir.path()));
    }

    #[test]
    fn path_inside_tolerates_windows_backslash() {
        let dir = TempDir::new().unwrap();
        let abs = dir.path().join("memory").join("file.md");
        // Convert to backslash form like a Windows vendor would emit.
        let win_style = abs.to_string_lossy().replace('/', "\\");
        assert!(path_inside(&win_style, dir.path()));
    }

    #[test]
    fn unrestricted_lookup_works() {
        let u = UnrestrictedAgents::from_names(["總管", "dev"]);
        assert!(u.contains("總管"));
        assert!(u.contains("dev"));
        assert!(!u.contains("旅遊"));
        assert!(!u.contains(""));
    }

    #[test]
    fn unrestricted_empty_matches_no_one() {
        let u = UnrestrictedAgents::default();
        assert!(!u.contains("總管"));
    }

    #[test]
    fn unrestricted_from_empty_iter() {
        let u = UnrestrictedAgents::from_names::<_, String>(std::iter::empty());
        assert!(u.names().is_empty());
    }
}
