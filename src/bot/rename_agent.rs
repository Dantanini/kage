//! `/rename` admin: rename an agent's TG topic, repo dir, and
//! `config.yaml` entry as a single atomic-ish operation.
//!
//! Steps (best-effort rollback on failure):
//!
//! 1. `editForumTopic` against TG — visible rename in the forum.
//! 2. `mv agents/<old>/ agents/<new>/` on disk.
//! 3. Surgical line-edit of `config.yaml` to update both `name:` and
//!    `repo_path:` within the matched agent block. Comments + ordering
//!    preserved (we never re-serialise YAML).
//!
//! If step 2 fails, we attempt to roll back step 1 (rename TG topic
//! back to `old`). If step 3 fails, we attempt to roll back step 2
//! (mv dir back). The kage daemon must be restarted afterwards to
//! pick up the new agent name.

use std::path::Path;

use thiserror::Error;

use crate::bot::discover::sanitize_topic_name;

/// `/rename` parse — kept as its own command (no args, button UX).
#[derive(Debug, PartialEq, Eq)]
pub enum RenameCommand {
    /// User typed `/rename` (no args).
    AgentPicker,
}

/// Recognise the `/rename` slash command (case-insensitive,
/// `/rename@botname` form accepted).
pub fn parse_rename_command(text: &str) -> Option<RenameCommand> {
    let trimmed = text.trim();
    let head = trimmed.split('@').next().unwrap_or(trimmed);
    if head.eq_ignore_ascii_case(crate::bot::commands::CommandId::Rename.keyword()) {
        Some(RenameCommand::AgentPicker)
    } else {
        None
    }
}

/// Wire format for the rename agent-picker callback.
///
/// - `rn_a:<agent>:<thread_id>` → owner picked agent X (with thread Y)
/// - `rn_c`                     → cancel
#[derive(Debug, PartialEq, Eq)]
pub enum RenameCallback {
    /// Agent picked — prompt for new name + register PendingPrompt.
    PickedAgent {
        /// Existing agent name (must match config.yaml).
        agent: String,
        /// Forum thread id this agent owns.
        thread_id: i32,
    },
    /// Cancel the menu.
    Cancel,
}

impl RenameCallback {
    /// Encode for `callback_data`.
    pub fn to_data(&self) -> String {
        match self {
            RenameCallback::PickedAgent { agent, thread_id } => {
                format!("rn_a:{agent}:{thread_id}")
            }
            RenameCallback::Cancel => "rn_c".to_string(),
        }
    }

    /// Parse `callback_data`. Returns `None` for non-rename callbacks.
    pub fn from_data(data: &str) -> Option<Self> {
        if data == "rn_c" {
            return Some(RenameCallback::Cancel);
        }
        if let Some(rest) = data.strip_prefix("rn_a:") {
            let (agent, tid_str) = rest.rsplit_once(':')?;
            if agent.is_empty() {
                return None;
            }
            let thread_id: i32 = tid_str.parse().ok()?;
            return Some(RenameCallback::PickedAgent {
                agent: agent.to_string(),
                thread_id,
            });
        }
        None
    }
}

/// Errors raised during a rename attempt. Step-tagged so the operator
/// can tell where it failed.
#[derive(Debug, Error)]
pub enum RenameError {
    /// New name didn't pass the sanitiser.
    #[error("invalid new name: {0}")]
    InvalidName(String),
    /// `agents/<old>` doesn't exist.
    #[error("agent dir {0} does not exist")]
    DirMissing(String),
    /// `agents/<new>` already exists — refuse to overwrite.
    #[error("agent dir for new name {0:?} already exists; rename aborted")]
    NewExists(String),
    /// `config.yaml` doesn't contain the old agent name.
    #[error("config.yaml has no agent named {0:?}")]
    NotInConfig(String),
    /// Underlying file-system operation failed at the named step.
    #[error("io at step {step}: {source}")]
    Io {
        /// Which step ("mv", "config_write", "config_read").
        step: &'static str,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
}

/// Outcome of a successful rename — handed back to the caller so the
/// confirmation TG message can name names.
#[derive(Debug, Clone)]
pub struct RenameOutcome {
    /// New canonical agent name (post-sanitise).
    pub new_name: String,
    /// New absolute path of the agent directory.
    pub new_dir: std::path::PathBuf,
}

/// Run steps 2 + 3 (filesystem + config). Step 1 (`editForumTopic`)
/// is teloxide-bound and lives in the caller. Best-effort rollback on
/// config.yaml failure.
pub fn rename_agent_local(
    data_dir: &Path,
    old: &str,
    raw_new: &str,
) -> Result<RenameOutcome, RenameError> {
    let new = sanitize_topic_name(raw_new)
        .map_err(|e| RenameError::InvalidName(format!("{e}")))?;
    if old == new {
        return Err(RenameError::InvalidName(
            "new name is identical to the old one".to_string(),
        ));
    }

    let agents_root = data_dir.join("agents");
    let old_dir = agents_root.join(old);
    let new_dir = agents_root.join(&new);
    if !old_dir.exists() {
        return Err(RenameError::DirMissing(old.to_string()));
    }
    if new_dir.exists() {
        return Err(RenameError::NewExists(new));
    }

    let config_path = data_dir.join("config.yaml");
    if !config_path.exists() {
        return Err(RenameError::NotInConfig(old.to_string()));
    }
    let raw = std::fs::read_to_string(&config_path).map_err(|e| RenameError::Io {
        step: "config_read",
        source: e,
    })?;
    let updated = rename_in_config(&raw, old, &new)?;

    // Step 2 first (cheaper to rollback than config edit).
    std::fs::rename(&old_dir, &new_dir).map_err(|e| RenameError::Io {
        step: "mv",
        source: e,
    })?;
    // Step 3: write config atomically. On failure, mv dir back.
    let tmp = config_path.with_extension("yaml.tmp");
    if let Err(e) = std::fs::write(&tmp, &updated) {
        let _ = std::fs::rename(&new_dir, &old_dir);
        return Err(RenameError::Io {
            step: "config_write",
            source: e,
        });
    }
    if let Err(e) = std::fs::rename(&tmp, &config_path) {
        let _ = std::fs::rename(&new_dir, &old_dir);
        return Err(RenameError::Io {
            step: "config_write",
            source: e,
        });
    }
    Ok(RenameOutcome {
        new_name: new,
        new_dir,
    })
}

/// Replace the `name:` + `repo_path:` lines for `old` within the
/// matching agent block. Other agents and surrounding comments stay
/// byte-identical. Public for unit tests.
pub fn rename_in_config(raw: &str, old: &str, new: &str) -> Result<String, RenameError> {
    let lines: Vec<&str> = raw.lines().collect();

    // Find the first `- name: <old>` line (list-item form). Match
    // allows leading whitespace + optional trailing whitespace; the
    // value is exactly `old` (no surrounding quotes — kage's config
    // doesn't use quoted names).
    let target = format!("name: {old}");
    let target_quoted_single = format!("name: '{old}'");
    let target_quoted_double = format!("name: \"{old}\"");
    let block_start = lines.iter().position(|l| {
        let t = l.trim_start();
        if !t.starts_with("- ") {
            return false;
        }
        let after_dash = t.trim_start_matches("- ").trim_start();
        // Strip any trailing inline comment + whitespace before comparing.
        let payload = after_dash.split('#').next().unwrap_or(after_dash).trim_end();
        payload == target || payload == target_quoted_single || payload == target_quoted_double
    });
    let Some(start) = block_start else {
        return Err(RenameError::NotInConfig(old.to_string()));
    };

    // Walk forward until the next list-item under `agents:` or a
    // top-level key. That's the end of this agent's block.
    let mut end = lines.len();
    for (i, line) in lines.iter().enumerate().skip(start + 1) {
        let t = line.trim_start();
        // Next agent in the list.
        if t.starts_with("- name:") {
            end = i;
            break;
        }
        // Top-level key (col 0, ends with `:`).
        if !line.is_empty()
            && line.len() == t.len()
            && (line.contains(':'))
        {
            end = i;
            break;
        }
    }

    // Edit lines within [start, end).
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        if i == start {
            // Replace `name: <old>` with `name: <new>` preserving
            // indentation + any post-value whitespace/comments.
            let replaced = line.replace(&target, &format!("name: {new}"))
                .replace(&target_quoted_single, &format!("name: '{new}'"))
                .replace(&target_quoted_double, &format!("name: \"{new}\""));
            out.push(replaced);
        } else if (start..end).contains(&i) {
            // Within block — repo_path: ./agents/<old> → ./agents/<new>.
            // Match the most common forms.
            let needle = format!("./agents/{old}");
            let replaced = if line.contains(&needle) {
                line.replace(&needle, &format!("./agents/{new}"))
            } else {
                line.to_string()
            };
            out.push(replaced);
        } else {
            out.push(line.to_string());
        }
    }
    let trailing_newline = raw.ends_with('\n');
    let mut joined = out.join("\n");
    if trailing_newline && !joined.ends_with('\n') {
        joined.push('\n');
    }
    Ok(joined)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parse_rename_accepts_basic() {
        assert_eq!(
            parse_rename_command("/rename"),
            Some(RenameCommand::AgentPicker)
        );
        assert_eq!(
            parse_rename_command("/RENAME@KageBot"),
            Some(RenameCommand::AgentPicker)
        );
        assert!(parse_rename_command("/effort").is_none());
        assert!(parse_rename_command("not a command").is_none());
    }

    #[test]
    fn callback_picked_agent_roundtrips() {
        let cb = RenameCallback::PickedAgent {
            agent: "travel".into(),
            thread_id: 66,
        };
        let s = cb.to_data();
        assert!(s.len() <= 64);
        assert_eq!(RenameCallback::from_data(&s), Some(cb));
    }

    #[test]
    fn callback_cancel_roundtrips() {
        assert_eq!(
            RenameCallback::from_data("rn_c"),
            Some(RenameCallback::Cancel)
        );
        assert_eq!(RenameCallback::Cancel.to_data(), "rn_c");
    }

    #[test]
    fn callback_rejects_malformed() {
        assert!(RenameCallback::from_data("rn_a:not-a-number").is_none());
        assert!(RenameCallback::from_data("rn_a::1").is_none());
        assert!(RenameCallback::from_data("eff_c").is_none());
    }

    #[test]
    fn rename_in_config_swaps_both_lines() {
        let raw = "\
agents:
  - name: travel
    repo_path: ./agents/travel
    thread_id: 66
  - name: 總管
    repo_path: ./agents/總管
    thread_id: 6
kokoro:
  path: ./kokoro
";
        let out = rename_in_config(raw, "travel", "旅遊").unwrap();
        assert!(out.contains("name: 旅遊"));
        assert!(out.contains("repo_path: ./agents/旅遊"));
        // 總管 untouched.
        assert!(out.contains("name: 總管"));
        assert!(out.contains("repo_path: ./agents/總管"));
        // kokoro still there.
        assert!(out.contains("kokoro:"));
    }

    #[test]
    fn rename_in_config_does_not_bleed_across_agents() {
        // Both agents have very similar repo_path; the replacement
        // must hit only the matching agent's block.
        let raw = "\
agents:
  - name: a
    repo_path: ./agents/a
    keywords: [\"./agents/b\"]
  - name: b
    repo_path: ./agents/b
";
        // Renaming `a` should not touch the `./agents/b` mention in
        // a's keywords field — wait, that's actually inside a's block,
        // so it should be replaced if it matched. Let's verify it
        // doesn't replace `b`'s repo_path though.
        let out = rename_in_config(raw, "a", "alpha").unwrap();
        assert!(out.contains("name: alpha"));
        assert!(out.contains("repo_path: ./agents/alpha"));
        // b's block untouched.
        assert!(out.contains("name: b"));
        assert!(out.contains("repo_path: ./agents/b"));
    }

    #[test]
    fn rename_in_config_errors_when_old_missing() {
        let raw = "agents:\n  - name: x\n    repo_path: ./agents/x\n";
        let err = rename_in_config(raw, "missing", "new").unwrap_err();
        assert!(matches!(err, RenameError::NotInConfig(_)));
    }

    #[test]
    fn rename_in_config_preserves_comments() {
        let raw = "\
# top comment
agents:
  # comment before agent
  - name: x         # inline comment
    repo_path: ./agents/x
    # mid-block comment
    thread_id: 1
kokoro: {}
";
        let out = rename_in_config(raw, "x", "y").unwrap();
        assert!(out.contains("# top comment"));
        assert!(out.contains("# comment before agent"));
        assert!(out.contains("# inline comment"));
        assert!(out.contains("# mid-block comment"));
        assert!(out.contains("name: y"));
        assert!(out.contains("repo_path: ./agents/y"));
    }

    #[test]
    fn rename_agent_local_renames_dir_and_config() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agents").join("travel")).unwrap();
        std::fs::write(
            dir.path().join("agents").join("travel").join("boundary.yaml"),
            "allowed_roles: [owner]\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "agents:\n  - name: travel\n    repo_path: ./agents/travel\n    thread_id: 66\n",
        )
        .unwrap();

        let outcome = rename_agent_local(dir.path(), "travel", "旅遊").unwrap();
        assert_eq!(outcome.new_name, "旅遊");
        assert!(outcome.new_dir.exists());
        assert!(!dir.path().join("agents").join("travel").exists());

        let cfg =
            std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
        assert!(cfg.contains("name: 旅遊"));
        assert!(cfg.contains("repo_path: ./agents/旅遊"));
    }

    #[test]
    fn rename_agent_local_refuses_identical_name() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agents").join("a")).unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "agents:\n  - name: a\n    repo_path: ./agents/a\n",
        )
        .unwrap();
        let err = rename_agent_local(dir.path(), "a", "a").unwrap_err();
        assert!(matches!(err, RenameError::InvalidName(_)));
    }

    #[test]
    fn rename_agent_local_refuses_when_new_dir_exists() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agents").join("a")).unwrap();
        std::fs::create_dir_all(dir.path().join("agents").join("b")).unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "agents:\n  - name: a\n    repo_path: ./agents/a\n  - name: b\n    repo_path: ./agents/b\n",
        )
        .unwrap();
        let err = rename_agent_local(dir.path(), "a", "b").unwrap_err();
        assert!(matches!(err, RenameError::NewExists(_)));
    }
}
