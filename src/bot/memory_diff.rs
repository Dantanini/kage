//! (2) the parsed plumbing output (`XY name\n`) is stable and trivial
//! to truncate. Best-effort — any git failure becomes "no hint", never
//! blocks dispatch.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::process::Command;

/// Audit follow-up #58 (A-5 + C-6): cache `git status --short` results
/// for [`MEMORY_CHANGES_TTL`] so we don't spawn one git subprocess per
/// dispatch on a hot loop. Worst-case staleness: 5 minutes of "no
/// changes" reported when there actually are some — acceptable because
/// R23 is a best-effort hint, not authoritative state.
const MEMORY_CHANGES_TTL: Duration = Duration::from_secs(300);

struct ChangesCacheEntry {
    summary: Option<String>,
    fetched_at: Instant,
}

fn changes_cache() -> &'static Mutex<HashMap<PathBuf, ChangesCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, ChangesCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

const MAX_CHANGE_LINES: usize = 50;

/// Run `git status --short` on `repo`. Returns:
/// - `None` — repo clean, not a git repo, or git is unavailable (best-effort).
/// - `Some(summary)` — short multi-line list, one entry per line.
///
/// Each line is the plumbing format: two status chars, a space, the
/// path, e.g. `?? new.md` or ` M edit.md`. Output is truncated to
/// [`MAX_CHANGE_LINES`].
///
/// Audit follow-up #58 (A-5 + C-6): results are cached for
/// [`MEMORY_CHANGES_TTL`] per repo path so a dispatch hot loop doesn't
/// fork one git subprocess per turn. Cache key is the repo path
/// itself; staleness window matches the design doc's "best-effort"
/// promise (R23 hint, not authoritative).
pub async fn memory_changes(repo: &Path) -> Option<String> {
    if !repo.exists() {
        return None;
    }

    // Cache check — drop the guard before any await so we never hold
    // the std Mutex across `.await`.
    {
        let guard = changes_cache().lock().ok()?;
        if let Some(entry) = guard.get(repo) {
            if entry.fetched_at.elapsed() < MEMORY_CHANGES_TTL {
                return entry.summary.clone();
            }
        }
    }

    let summary = run_git_status(repo).await;

    if let Ok(mut guard) = changes_cache().lock() {
        guard.insert(
            repo.to_path_buf(),
            ChangesCacheEntry {
                summary: summary.clone(),
                fetched_at: Instant::now(),
            },
        );
    }

    summary
}

async fn run_git_status(repo: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .arg("status")
        .arg("--short")
        .output()
        .await
        .ok()?;

    if !out.status.success() {
        return None;
    }

    let stdout = String::from_utf8(out.stdout).ok()?;
    let trimmed = stdout.trim_end();
    if trimmed.is_empty() {
        return None;
    }

    let mut lines: Vec<&str> = trimmed.lines().take(MAX_CHANGE_LINES).collect();
    let total = trimmed.lines().count();
    let suffix;
    if total > MAX_CHANGE_LINES {
        suffix = format!("… ({} more)", total - MAX_CHANGE_LINES);
        lines.push(&suffix);
    }
    Some(lines.join("\n"))
}

/// Audit follow-up #58 (A-5): clear the in-process cache. Useful when
/// the operator knows the on-disk state just changed (e.g. after a
/// scripted `git commit`) and wants the next dispatch to see fresh
/// data without waiting [`MEMORY_CHANGES_TTL`].
pub fn invalidate_changes_cache() {
    if let Ok(mut guard) = changes_cache().lock() {
        guard.clear();
    }
}

/// Build the prompt hint prepended to the user's question. Empty string
/// when `changes` is `None`. Written in Chinese-first wording because
/// every kage agent's audience is Owner (and partner / family) operating in
/// 繁體中文; English-only would force agents to mentally re-translate.
pub fn format_memory_hint(changes: Option<&str>) -> String {
    match changes {
        None => String::new(),
        Some(s) => format!(
            "\n\n[記憶倉異動偵測 — 以下檔案在你的 repo 中有未提交變更 (git status --short)：\n{s}\n判斷是否與當前問題相關；若相關用你的 file tool 讀取，必要時更新記憶。無關就忽略。]"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;
    use tempfile::tempdir;

    fn init_repo(path: &Path) {
        StdCommand::new("git")
            .arg("-C")
            .arg(path)
            .args(["init", "--quiet"])
            .status()
            .expect("git init");
        // Some CI runners have no global user; configure local so commits
        // would succeed even if we extended these tests.
        for (k, v) in [("user.email", "test@example.com"), ("user.name", "test")] {
            StdCommand::new("git")
                .arg("-C")
                .arg(path)
                .args(["config", k, v])
                .status()
                .expect("git config");
        }
    }

    #[tokio::test]
    async fn returns_none_for_missing_path() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("nope");
        assert!(memory_changes(&missing).await.is_none());
    }

    #[tokio::test]
    async fn returns_none_for_non_git_dir() {
        let dir = tempdir().unwrap();
        // Plain directory — no .git — git status exits non-zero.
        assert!(memory_changes(dir.path()).await.is_none());
    }

    #[tokio::test]
    async fn returns_none_for_clean_repo() {
        let dir = tempdir().unwrap();
        init_repo(dir.path());
        assert!(memory_changes(dir.path()).await.is_none());
    }

    #[tokio::test]
    async fn detects_untracked_file() {
        let dir = tempdir().unwrap();
        init_repo(dir.path());
        std::fs::write(dir.path().join("notes.md"), "hello").unwrap();

        let changes = memory_changes(dir.path()).await.expect("untracked");
        assert!(changes.contains("notes.md"), "should mention notes.md: {changes:?}");
        assert!(changes.contains("??"), "should be untracked marker: {changes:?}");
    }

    #[tokio::test]
    async fn truncates_excess_entries() {
        let dir = tempdir().unwrap();
        init_repo(dir.path());
        for i in 0..MAX_CHANGE_LINES + 5 {
            std::fs::write(dir.path().join(format!("f{i}.md")), "x").unwrap();
        }

        let changes = memory_changes(dir.path()).await.expect("untracked");
        // Capped + suffix line — exactly MAX + 1 lines.
        assert_eq!(changes.lines().count(), MAX_CHANGE_LINES + 1);
        assert!(changes.contains("more)"), "should append more-count suffix: {changes:?}");
    }

    #[test]
    fn format_memory_hint_empty_when_no_changes() {
        assert_eq!(format_memory_hint(None), "");
    }

    #[test]
    fn format_memory_hint_includes_chinese_lead() {
        let s = format_memory_hint(Some("?? foo.md"));
        assert!(s.contains("記憶倉異動偵測"));
        assert!(s.contains("?? foo.md"));
    }
}
