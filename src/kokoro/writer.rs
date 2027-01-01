
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::{DateTime, Datelike, FixedOffset, Local, Timelike};
use serde::{Deserialize, Serialize};

use super::frontmatter::{render, validate, EntryType, Frontmatter};

/// Who originated this memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// Owner authored / decided / surfaced this.
    Owner,
    /// AI proposed / observed / suggested this.
    Ai,
    /// Co-produced in conversation; not cleanly attributable.
    Collab,
}

/// Errors emitted by the writer.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// Frontmatter validation failed.
    #[error("frontmatter validation failed: {0:?}")]
    BadFrontmatter(Vec<String>),

    /// Frontmatter render failed.
    #[error("render error: {0}")]
    Render(#[from] super::frontmatter::FrontmatterError),

    /// IO error.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// New entry to be written.
#[derive(Debug, Clone)]
pub struct NewEntry<'a> {
    /// Short title.
    pub name: &'a str,
    /// One-line index description.
    pub description: &'a str,
    /// Entry classification.
    pub entry_type: EntryType,
    pub origin: Origin,
    /// Owning agent name.
    pub agent: &'a str,
    /// Markdown body (the actual content).
    pub body: &'a str,
}

/// Append a memory entry to an agent's memory dir.
///
/// Returns the absolute path of the file written.
pub fn append_entry(repo: &Path, entry: NewEntry<'_>) -> Result<PathBuf, WriteError> {
    let now: DateTime<FixedOffset> = Local::now().fixed_offset();
    let meta = Frontmatter {
        name: entry.name.to_string(),
        description: entry.description.to_string(),
        entry_type: entry.entry_type,
        origin: entry.origin,
        created_at: now,
        agent: entry.agent.to_string(),
    };

    let errors = validate(&meta);
    if !errors.is_empty() {
        return Err(WriteError::BadFrontmatter(errors));
    }

    let memory_dir = super::repo_files::memory_dir(repo);
    fs::create_dir_all(&memory_dir)?;

    let file_path = memory_dir.join(filename_for(&meta));
    let rendered = render(&meta, entry.body)?;
    fs::write(&file_path, rendered)?;
    Ok(file_path)
}

fn filename_for(meta: &Frontmatter) -> String {
    let slug = slugify(&meta.name);
    let ts = meta.created_at;
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{}.md",
        ts.year(),
        ts.month(),
        ts.day(),
        ts.hour(),
        ts.minute(),
        ts.second(),
        slug,
    )
}

fn slug_pattern() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"[^a-z0-9一-鿿]+").unwrap())
}

fn slugify(name: &str) -> String {
    let lower = name.to_lowercase();
    let cleaned = slug_pattern().replace_all(&lower, "-");
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "entry".into()
    } else {
        trimmed.chars().take(40).collect()
    }
}

/// Iterate `.md` files under `<repo>/memory/` and return `Counter<Origin>`.
///
/// Used by the "AI vs Owner origin ratio" monitor (see consolidate.rs).
/// Entries with malformed / missing frontmatter are skipped silently.
pub fn count_origins(repo: &Path) -> std::io::Result<Counter<Origin>> {
    let mut counts: Counter<Origin> = Counter::new();
    let mem = super::repo_files::memory_dir(repo);
    if !mem.exists() {
        return Ok(counts);
    }
    walk_md(&mem, &mut |path| {
        if let Ok(text) = fs::read_to_string(path) {
            if let Ok(parsed) = super::frontmatter::parse(&text) {
                *counts.entry(parsed.meta.origin).or_insert(0) += 1;
            }
        }
    })?;
    Ok(counts)
}

/// Recursive walk helper.
fn walk_md(dir: &Path, f: &mut dyn FnMut(&Path)) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            walk_md(&path, f)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("md") {
            f(&path);
        }
    }
    Ok(())
}

/// Tiny `Counter<K>` so we don't depend on `itertools` just for this.
mod counter_impl {
    use std::collections::HashMap;
    use std::hash::Hash;

    /// Lightweight counter wrapper around `HashMap<K, usize>`.
    #[derive(Debug, Clone, Default)]
    pub struct Counter<K: Eq + Hash>(HashMap<K, usize>);

    impl<K: Eq + Hash> Counter<K> {
        /// New empty counter.
        pub fn new() -> Self {
            Self(HashMap::new())
        }
        /// Mutable entry access (for `+= 1`).
        pub fn entry(&mut self, k: K) -> std::collections::hash_map::Entry<'_, K, usize> {
            self.0.entry(k)
        }
        /// Get the count for a key, or 0.
        pub fn get(&self, k: &K) -> usize {
            self.0.get(k).copied().unwrap_or(0)
        }
        /// Total count across all keys.
        pub fn total(&self) -> usize {
            self.0.values().sum()
        }
    }
}

pub use counter_impl::Counter;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn append_entry_writes_file_with_frontmatter() {
        let repo = TempDir::new().unwrap();
        let entry = NewEntry {
            name: "test entry",
            description: "for unit test",
            entry_type: EntryType::Event,
            origin: Origin::Owner,
            agent: "finance",
            body: "## body\nsome content\n",
        };
        let path = append_entry(repo.path(), entry).unwrap();
        assert!(path.exists());
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("---\n"));
        assert!(content.contains("name: test entry"));
        assert!(content.contains("origin: owner"));
        assert!(content.contains("agent: finance"));
        assert!(content.contains("some content"));
    }

    #[test]
    fn append_entry_creates_memory_dir() {
        let repo = TempDir::new().unwrap();
        assert!(!repo.path().join("memory").exists());
        let entry = NewEntry {
            name: "x",
            description: "y",
            entry_type: EntryType::Event,
            origin: Origin::Ai,
            agent: "a",
            body: "z",
        };
        append_entry(repo.path(), entry).unwrap();
        assert!(repo.path().join("memory").exists());
    }

    #[test]
    fn append_entry_rejects_empty_name() {
        let repo = TempDir::new().unwrap();
        let entry = NewEntry {
            name: "  ",
            description: "y",
            entry_type: EntryType::Event,
            origin: Origin::Ai,
            agent: "a",
            body: "z",
        };
        let err = append_entry(repo.path(), entry).unwrap_err();
        match err {
            WriteError::BadFrontmatter(ref errs) => {
                assert!(errs.iter().any(|e| e.contains("name")));
            }
            _ => panic!("expected BadFrontmatter, got {err:?}"),
        }
    }

    #[test]
    fn slugify_handles_chinese() {
        let s = slugify("demo1 加碼決策");
        assert!(s.contains("demo1"));
        assert!(s.contains("加碼決策"));
        assert!(!s.starts_with('-'));
        assert!(!s.ends_with('-'));
    }

    #[test]
    fn slugify_replaces_punctuation() {
        let s = slugify("Hello, World!");
        assert_eq!(s, "hello-world");
    }

    #[test]
    fn slugify_caps_at_40_chars() {
        let s = slugify(&"a".repeat(100));
        assert!(s.chars().count() <= 40);
    }

    #[test]
    fn count_origins_aggregates_existing_files() {
        let repo = TempDir::new().unwrap();
        for (i, origin) in [Origin::Owner, Origin::Owner, Origin::Ai].iter().enumerate() {
            let entry = NewEntry {
                name: &format!("entry-{i}"),
                description: "d",
                entry_type: EntryType::Event,
                origin: *origin,
                agent: "a",
                body: "b",
            };
            append_entry(repo.path(), entry).unwrap();
            // Ensure unique filenames by sleeping not required since each
            // filename has slug suffix; but just in case clock granularity:
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let counts = count_origins(repo.path()).unwrap();
        assert_eq!(counts.get(&Origin::Owner), 2);
        assert_eq!(counts.get(&Origin::Ai), 1);
        assert_eq!(counts.total(), 3);
    }

    #[test]
    fn count_origins_returns_empty_when_no_memory_dir() {
        let repo = TempDir::new().unwrap();
        let counts = count_origins(repo.path()).unwrap();
        assert_eq!(counts.total(), 0);
    }
}
