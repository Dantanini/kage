
use std::path::{Path, PathBuf};

/// Directory holding the per-agent rule files, relative to the data dir.
pub const RULES_REL_DIR: &str = "reviewer/agents";

/// Rule file for `agent`, e.g. `<data_dir>/reviewer/agents/財務.md`.
///
/// The agent name is used verbatim (they are Chinese and already act as
/// directory names elsewhere in kage), but any path separator is rejected by
/// [`load`] so a crafted agent name cannot escape the directory.
pub fn rules_path(data_dir: &Path, agent: &str) -> PathBuf {
    data_dir.join(RULES_REL_DIR).join(format!("{agent}.md"))
}

/// Load `agent`'s extra reviewer rules, or `None` when there are none.
///
/// A missing file is the normal case and means "base rules only" — most agents
/// will never need their own. An empty or whitespace-only file counts as none,
/// so blanking a file is a valid way to turn the extras off without deleting it.
pub fn load(data_dir: &Path, agent: &str) -> Option<String> {
    // Defence in depth: agent names come from config.yaml, which the owner
    // writes — but a name containing `/` or `..` would otherwise read an
    // arbitrary file, so refuse rather than trust.
    if agent.contains('/') || agent.contains('\\') || agent.contains("..") {
        return None;
    }
    let body = std::fs::read_to_string(rules_path(data_dir, agent)).ok()?;
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, agent: &str, body: &str) {
        let p = rules_path(dir, agent);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn missing_file_means_base_rules_only() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(load(d.path(), "財務"), None);
    }

    #[test]
    fn a_blank_file_turns_the_extras_off_without_deleting_it() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "財務", "   \n\n  ");
        assert_eq!(load(d.path(), "財務"), None);
    }

    #[test]
    fn loads_and_trims_the_rules() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "財務", "\n停損價不保證成交。\n");
        assert_eq!(load(d.path(), "財務").as_deref(), Some("停損價不保證成交。"));
    }

    #[test]
    fn rules_live_outside_every_agent_repo() {
        // 這是這個模組存在的安全前提：agent 對自己的 repo 有完整寫入權，所以
        // 規則若放在 agent repo 裡，agent 就能自己把守衛關掉而沒有人會發現。
        let d = tempfile::tempdir().unwrap();
        let p = rules_path(d.path(), "財務");
        assert!(p.starts_with(d.path().join("reviewer")), "必須在 data dir 的 reviewer/ 底下");
        assert!(!p.to_string_lossy().contains("agents/財務/"), "不可以落在 agent 自己的 repo");
    }

    #[test]
    fn a_traversing_agent_name_reads_nothing() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("secret.md"), "不該被讀到").unwrap();
        assert_eq!(load(d.path(), "../secret"), None);
        assert_eq!(load(d.path(), "a/b"), None);
    }
}
