//! 4-layer memory reader.
//!
//! Reads `TLDR.md` / `SUMMARY.md` / `CONTEXT.md` from an agent repo, or the
//! full `memory/` tree at depth 4. Each layer has a soft byte budget — content
//! over budget is truncated with a `[... truncated]` marker at a UTF-8
//! character boundary close to the budget.
//!
//! # Layout assumed
//! ```text
//! <agent-repo>/
//! ├── TLDR.md       (depth 1)
//! ├── SUMMARY.md    (depth 2)
//! ├── CONTEXT.md    (depth 3)
//! └── memory/       (depth 4 — recursive .md tree)
//! ```

use std::fs;
use std::path::{Path, PathBuf};

use tracing::warn;

use super::{budget, Depth};

pub const fn soft_limit(depth: Depth) -> Option<usize> {
    match depth {
        Depth::Tldr => Some(4_000),
        Depth::Summary => Some(12_000),
        Depth::Context | Depth::Full => None,
    }
}

/// True when a full-pass layer body exceeds its soft limit (signal to sink detail).
pub fn over_soft_limit(depth: Depth, body_len: usize) -> bool {
    matches!(soft_limit(depth), Some(limit) if body_len > limit)
}

/// Result of reading a layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    /// Which depth was requested.
    pub depth: Depth,
    /// Bytes actually returned.
    pub bytes_read: usize,
    /// Files contributing to the result, relative to the agent repo root.
    pub files_read: Vec<String>,
    /// Concatenated content.
    pub content: String,
    /// Whether content was truncated to fit budget.
    pub truncated: bool,
}

/// Errors emitted by the reader.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// Agent repo not found on disk.
    #[error("agent repo not found: {0}")]
    RepoMissing(PathBuf),

    /// Layer file not present (e.g. `TLDR.md`).
    #[error("layer file missing at {0}")]
    LayerMissing(PathBuf),

    /// IO error.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

const FULL_DIR_NAME: &str = super::repo_files::MEMORY_DIR.rel;

fn layer_filename(depth: Depth) -> Option<&'static str> {
    match depth {
        Depth::Tldr => Some("TLDR.md"),
        Depth::Summary => Some("SUMMARY.md"),
        Depth::Context => Some("CONTEXT.md"),
        Depth::Full => None,
    }
}

/// Truncate `text` to at most `limit` bytes, ending on a UTF-8 char
/// boundary, and append a marker if truncated.
fn truncate_to_budget(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_string(), false);
    }
    // Walk char boundaries from the right until we fit under limit.
    let mut cut = limit.min(text.len());
    while !text.is_char_boundary(cut) && cut > 0 {
        cut -= 1;
    }
    let mut out = text[..cut].to_string();
    out.push_str("\n... [truncated]");
    (out, true)
}

/// Read a single layer from an agent repo.
///
/// Depth 1-3: reads the corresponding `TLDR.md` / `SUMMARY.md` / `CONTEXT.md`
/// file with byte-budget truncation.
///
/// Depth 4: recursively concatenates all `.md` files under `memory/`, sorted
/// by relative path. No truncation.
pub fn read_layer(repo: &Path, depth: Depth) -> Result<Read, ReadError> {
    if !repo.exists() {
        return Err(ReadError::RepoMissing(repo.to_path_buf()));
    }

    if let Some(name) = layer_filename(depth) {
        return read_single_layer(repo, depth, name);
    }
    read_full(repo)
}

fn read_single_layer(repo: &Path, depth: Depth, filename: &str) -> Result<Read, ReadError> {
    let path = repo.join(filename);
    if !path.exists() {
        return Err(ReadError::LayerMissing(path));
    }
    let raw = fs::read_to_string(&path)?;
    // Strip YAML frontmatter (file-management metadata: name/type/created_at)
    // before sending to the LLM. It is noise to the model, and worse: it was
    // eating the whole byte budget, truncating the actual body (e.g. the
    // anti-fabrication iron rules in TLDR). The 4-layer architecture is taught
    // via `navigation_map`, NOT frontmatter, so stripping it is safe. Files
    // without frontmatter parse to Err → fall back to the raw text.
    let body = match super::frontmatter::parse(&raw) {
        Ok(parsed) => parsed.body,
        Err(_) => raw,
    };
    let (content, truncated) = match budget(depth) {
        Some(limit) => truncate_to_budget(&body, limit),
        None => (body, false),
    };
    if over_soft_limit(depth, content.len()) {
        warn!(
            target: "kage::kokoro",
            file = filename,
            bytes = content.len(),
            limit = soft_limit(depth).unwrap_or(0),
            "memory layer over soft limit — sink detail to a deeper layer to keep always-loaded layers lean"
        );
    }
    Ok(Read {
        depth,
        bytes_read: content.len(),
        files_read: vec![filename.to_string()],
        content,
        truncated,
    })
}

fn read_full(repo: &Path) -> Result<Read, ReadError> {
    let full_dir = repo.join(FULL_DIR_NAME);
    if !full_dir.exists() {
        // Empty memory/ is valid — return zero-length result.
        return Ok(Read {
            depth: Depth::Full,
            bytes_read: 0,
            files_read: Vec::new(),
            content: String::new(),
            truncated: false,
        });
    }

    let mut files = Vec::new();
    collect_md_files(&full_dir, &full_dir, &mut files)?;
    files.sort();

    let mut parts = Vec::with_capacity(files.len());
    let mut files_read = Vec::with_capacity(files.len());
    for rel in &files {
        let abs = full_dir.join(rel);
        let body = match fs::read_to_string(&abs) {
            Ok(s) => s,
            Err(_) => continue,
        };
        parts.push(format!("# === {} ===\n{}", rel, body));
        files_read.push(rel.clone());
    }
    let content = parts.join("\n\n");
    let bytes_read = content.len();
    Ok(Read {
        depth: Depth::Full,
        bytes_read,
        files_read,
        content,
        truncated: false,
    })
}

fn collect_md_files(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), ReadError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_md_files(root, &path, out)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("md") {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn make_repo() -> TempDir {
        let dir = TempDir::new().expect("tempdir");
        fs::write(dir.path().join("TLDR.md"), "tldr body").unwrap();
        fs::write(dir.path().join("SUMMARY.md"), "summary body").unwrap();
        fs::write(dir.path().join("CONTEXT.md"), "context body").unwrap();
        let mem = dir.path().join("memory");
        fs::create_dir_all(&mem).unwrap();
        fs::write(mem.join("a.md"), "alpha").unwrap();
        fs::write(mem.join("b.md"), "bravo").unwrap();
        let sub = mem.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("c.md"), "charlie").unwrap();
        dir
    }

    #[test]
    fn read_tldr_returns_file_content() {
        let repo = make_repo();
        let r = read_layer(repo.path(), Depth::Tldr).unwrap();
        assert_eq!(r.depth, Depth::Tldr);
        assert!(r.content.contains("tldr body"));
        assert_eq!(r.files_read, vec!["TLDR.md".to_string()]);
        assert!(!r.truncated);
    }

    #[test]
    fn tldr_strips_frontmatter_and_sends_body_in_full() {
        // DL-01 regression: the reader used to apply the byte budget to the RAW
        // file (frontmatter + body), so a ~180B YAML header ate the budget and
        // truncated the actual rules. After the fix: frontmatter is stripped and
        // L1 TLDR is sent in FULL (no truncation). Uses the real on-disk
        // frontmatter shape (incl. `+0800` created_at) to prove parse succeeds
        // on actual TLDR files, not just an idealized one.
        let dir = TempDir::new().unwrap();
        let long_rule = "鐵則：不准憑印象亂掰，準確性優先。".repeat(40); // >> old 200B budget
        let tldr = format!(
            "---\nname: test TLDR\ndescription: L1 scope\ntype: profile\n\
             origin: ai\ncreated_at: 2026-05-17T16:22:21+0800\nagent: test\n---\n\n\
             # Test — TLDR\n> {long_rule}\n"
        );
        fs::write(dir.path().join("TLDR.md"), &tldr).unwrap();
        let r = read_layer(dir.path(), Depth::Tldr).unwrap();
        // frontmatter keys must NOT leak to the model
        assert!(!r.content.contains("created_at"), "frontmatter leaked into prompt");
        assert!(!r.content.contains("type: profile"), "frontmatter leaked into prompt");
        // the full rule body must be present, untruncated
        assert!(r.content.contains("準確性優先"), "rule body missing");
        assert!(!r.truncated, "L1 TLDR must not be truncated");
        assert!(
            !r.content.contains("[truncated]"),
            "L1 must not carry truncation marker"
        );
    }

    #[test]
    fn tldr_without_frontmatter_falls_back_to_raw() {
        // assistant-style TLDR has no frontmatter; must still read fine.
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("TLDR.md"),
            "# assistant\nplain body, no frontmatter",
        )
        .unwrap();
        let r = read_layer(dir.path(), Depth::Tldr).unwrap();
        assert!(r.content.contains("plain body, no frontmatter"));
        assert!(!r.truncated);
    }

    #[test]
    fn soft_limit_flags_full_pass_layers() {
        assert!(!over_soft_limit(Depth::Tldr, 4_000));
        assert!(over_soft_limit(Depth::Tldr, 4_001));
        assert!(!over_soft_limit(Depth::Summary, 12_000));
        assert!(over_soft_limit(Depth::Summary, 12_001));
        // CONTEXT/FULL have no soft limit (truncation budget / on-demand instead).
        assert!(!over_soft_limit(Depth::Context, 100_000));
        assert!(!over_soft_limit(Depth::Full, 100_000));
    }

    #[test]
    fn read_summary_returns_file_content() {
        let repo = make_repo();
        let r = read_layer(repo.path(), Depth::Summary).unwrap();
        assert!(r.content.contains("summary body"));
    }

    #[test]
    fn read_context_returns_file_content() {
        let repo = make_repo();
        let r = read_layer(repo.path(), Depth::Context).unwrap();
        assert!(r.content.contains("context body"));
    }

    #[test]
    fn read_full_concatenates_memory_recursively() {
        let repo = make_repo();
        let r = read_layer(repo.path(), Depth::Full).unwrap();
        assert_eq!(r.depth, Depth::Full);
        assert_eq!(r.files_read, vec!["a.md", "b.md", "sub/c.md"]);
        assert!(r.content.contains("alpha"));
        assert!(r.content.contains("bravo"));
        assert!(r.content.contains("charlie"));
        assert!(!r.truncated);
    }

    #[test]
    fn read_truncates_when_over_budget() {
        // After DL-01/DL-02 only CONTEXT still truncates at its budget (TLDR and
        // SUMMARY are full-pass). Test the truncating layer on CONTEXT.
        let repo = TempDir::new().unwrap();
        let huge = "x".repeat(20_000); // > CONTEXT budget (12_000)
        fs::write(repo.path().join("CONTEXT.md"), &huge).unwrap();
        let r = read_layer(repo.path(), Depth::Context).unwrap();
        assert!(r.truncated);
        let limit = budget(Depth::Context).unwrap();
        assert!(r.content.len() < huge.len());
        assert!(r.content.len() <= limit + b"\n... [truncated]".len());
        assert!(r.content.ends_with("[truncated]"));

        // DL-01/DL-02 invariant: L1 TLDR and L2 SUMMARY must NOT truncate.
        fs::write(repo.path().join("TLDR.md"), &huge).unwrap();
        fs::write(repo.path().join("SUMMARY.md"), &huge).unwrap();
        let t = read_layer(repo.path(), Depth::Tldr).unwrap();
        let s = read_layer(repo.path(), Depth::Summary).unwrap();
        assert!(!t.truncated, "L1 TLDR must never truncate (DL-01)");
        assert!(!s.truncated, "L2 SUMMARY must never truncate (DL-02)");
        assert_eq!(t.content.len(), huge.len());
        assert_eq!(s.content.len(), huge.len());
        assert!(budget(Depth::Tldr).is_none());
        assert!(budget(Depth::Summary).is_none());
    }

    #[test]
    fn read_truncates_at_char_boundary_for_utf8() {
        let repo = TempDir::new().unwrap();
        // Each Chinese char is 3 bytes in UTF-8. 6000 chars = 18000 bytes, over
        // the CONTEXT budget (16000B), so it truncates. Verify the cut lands on
        // a char boundary (valid UTF-8). TLDR/SUMMARY no longer truncate → test
        // the boundary logic on CONTEXT.
        let content: String = "字".repeat(6000);
        fs::write(repo.path().join("CONTEXT.md"), &content).unwrap();
        let r = read_layer(repo.path(), Depth::Context).unwrap();
        assert!(r.truncated);
        assert!(std::str::from_utf8(r.content.as_bytes()).is_ok());
    }

    #[test]
    fn missing_repo_errors() {
        let nonexistent = std::path::PathBuf::from("/nonexistent-kage-test-path-zzz");
        let err = read_layer(&nonexistent, Depth::Tldr).unwrap_err();
        assert!(matches!(err, ReadError::RepoMissing(_)));
    }

    #[test]
    fn missing_layer_file_errors() {
        let repo = TempDir::new().unwrap(); // empty dir, no TLDR.md
        let err = read_layer(repo.path(), Depth::Tldr).unwrap_err();
        assert!(matches!(err, ReadError::LayerMissing(_)));
    }

    #[test]
    fn empty_memory_dir_returns_empty_full() {
        let repo = TempDir::new().unwrap();
        // No memory/ dir at all.
        let r = read_layer(repo.path(), Depth::Full).unwrap();
        assert_eq!(r.bytes_read, 0);
        assert_eq!(r.files_read, Vec::<String>::new());
        assert!(r.content.is_empty());
    }

    #[test]
    fn full_ignores_non_md_files() {
        let repo = TempDir::new().unwrap();
        let mem = repo.path().join("memory");
        fs::create_dir_all(&mem).unwrap();
        fs::write(mem.join("a.md"), "alpha").unwrap();
        fs::write(mem.join("b.txt"), "ignored").unwrap();
        fs::write(mem.join("c.json"), "{}").unwrap();
        let r = read_layer(repo.path(), Depth::Full).unwrap();
        assert_eq!(r.files_read, vec!["a.md"]);
        assert!(r.content.contains("alpha"));
        assert!(!r.content.contains("ignored"));
    }
}
