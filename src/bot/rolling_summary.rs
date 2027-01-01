
use std::path::{Path, PathBuf};

/// Soft byte budget — L0.5 is "compressed older context", not a fact
/// store. Anything over this means the consolidator failed to compress
/// enough; we truncate at the budget so the prompt cap doesn't blow up.
/// 2KB matches the design doc's L0.5 target.
const ROLLING_SUMMARY_BUDGET_BYTES: usize = 2_048;

/// Where the rolling summary file lives on disk.
pub fn rolling_summary_path(agent_repo: &Path) -> PathBuf {
    crate::kokoro::repo_files::ROLLING_SUMMARY.path(agent_repo)
}

/// Read the rolling summary if it exists and has non-whitespace content.
///
/// Returns `None` when:
/// - the file is missing (no consolidator run yet)
/// - the file is empty / whitespace-only (intentionally cleared)
/// - the file is unreadable (best-effort, never blocks dispatch)
pub fn read_rolling_summary(agent_repo: &Path) -> Option<String> {
    let path = rolling_summary_path(agent_repo);
    let content = std::fs::read_to_string(&path).ok()?;
    if content.trim().is_empty() {
        return None;
    }
    Some(truncate_to_budget(content))
}

/// Atomic write — tmp + rename so a crash mid-write can't leave a
/// half-written summary that breaks the next dispatch.
///
/// Creates `memory/` if missing. Caller is responsible for ensuring the
/// content is already within budget; this writes verbatim.
pub fn write_rolling_summary(agent_repo: &Path, content: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(crate::kokoro::repo_files::memory_dir(agent_repo))?;
    let final_path = rolling_summary_path(agent_repo);
    let tmp_path = crate::kokoro::repo_files::ROLLING_SUMMARY_TMP.path(agent_repo);
    std::fs::write(&tmp_path, content)?;
    std::fs::rename(&tmp_path, &final_path)?;
    Ok(())
}

/// Build the prompt block prepended to the user's question. Returns
/// an empty string when `content` is `None` so the format! call site
/// can append unconditionally.
///
/// Chinese-first wording — every kage agent's audience operates in
/// 繁體中文; English-only would force a mental re-translation step.
pub fn format_rolling_summary_hint(content: Option<&str>) -> String {
    match content {
        None => String::new(),
        Some(s) => format!(
            "\n\n[較舊對話的滾動摘要（由閒置 consolidator 用 Mem0 流程壓縮，比逐字 log 短但保留事實）：\n{s}\n]"
        ),
    }
}

fn truncate_to_budget(content: String) -> String {
    if content.len() <= ROLLING_SUMMARY_BUDGET_BYTES {
        return content;
    }
    let mut cut = ROLLING_SUMMARY_BUDGET_BYTES;
    while !content.is_char_boundary(cut) && cut > 0 {
        cut -= 1;
    }
    let mut out = content[..cut].to_string();
    out.push_str("\n…（rolling summary truncated to fit prompt budget）");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn read_returns_none_for_missing_file() {
        let dir = TempDir::new().unwrap();
        assert_eq!(read_rolling_summary(dir.path()), None);
    }

    #[test]
    fn read_returns_none_for_empty_file() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        std::fs::write(rolling_summary_path(dir.path()), "   \n\t\n").unwrap();
        assert_eq!(read_rolling_summary(dir.path()), None);
    }

    #[test]
    fn write_then_read_roundtrip() {
        let dir = TempDir::new().unwrap();
        let body = "User asked about stock ticker XYZ; the agent declined to give investment advice and suggested consulting the account owner.";
        write_rolling_summary(dir.path(), body).unwrap();
        let read = read_rolling_summary(dir.path()).expect("written content");
        assert_eq!(read.trim(), body);
    }

    #[test]
    fn write_creates_memory_subdir() {
        let dir = TempDir::new().unwrap();
        assert!(!dir.path().join("memory").exists());
        write_rolling_summary(dir.path(), "hi").unwrap();
        assert!(dir.path().join("memory").exists());
        assert!(rolling_summary_path(dir.path()).exists());
    }

    #[test]
    fn write_is_atomic_no_tmp_leftover() {
        let dir = TempDir::new().unwrap();
        write_rolling_summary(dir.path(), "body").unwrap();
        let tmp = dir.path().join("memory").join(".rolling-summary.md.tmp");
        assert!(!tmp.exists(), "tmp file should be renamed away");
    }

    #[test]
    fn read_truncates_oversized_content() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let oversized = "x".repeat(ROLLING_SUMMARY_BUDGET_BYTES + 500);
        std::fs::write(rolling_summary_path(dir.path()), &oversized).unwrap();
        let read = read_rolling_summary(dir.path()).expect("present");
        assert!(read.len() <= ROLLING_SUMMARY_BUDGET_BYTES + 100, "len={}", read.len());
        assert!(read.contains("truncated"));
    }

    #[test]
    fn format_hint_empty_when_no_content() {
        assert_eq!(format_rolling_summary_hint(None), "");
    }

    #[test]
    fn format_hint_includes_chinese_lead_and_body() {
        let hint = format_rolling_summary_hint(Some("test body"));
        assert!(hint.contains("較舊對話的滾動摘要"));
        assert!(hint.contains("test body"));
    }

    #[test]
    fn truncate_handles_utf8_boundary() {
        let body = "字".repeat(ROLLING_SUMMARY_BUDGET_BYTES); // 3 bytes per char
        let out = truncate_to_budget(body);
        assert!(out.is_char_boundary(out.len()));
        assert!(out.contains("truncated"));
    }
}
