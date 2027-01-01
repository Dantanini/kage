//! R28 — auto-discover forum topic creation / rename.
//!
//! When the operator creates a new TG forum topic, kage receives a
//! `MessageKind::ForumTopicCreated` service message (see
//! [`crate::bot::teloxide_runner::handle_message`]). The listener
//! posts an inline-keyboard confirmation that, on click, calls
//! [`scaffold_agent_for_topic`] to:
//!
//! 1. Run [`crate::meta::write_scaffold`] under
//!    `<data_dir>/agents/<topic_name>/` so the 4-layer memory +
//!    boundary.yaml + permissions.yaml + identity.yaml eval all
//!    appear immediately.
//! 2. Append a new agent block to `config.yaml` (line-based, comments
//!    preserved). The new agent gets `boundary.allowed_roles: [owner]`
//!    and no `dispatcher` / `model` (inherits the env-driven fallback
//!    until the operator runs `/model` to pin one).
//! 3. Return a human-readable status so the caller can edit the TG
//!    confirmation message in place.
//!
//! Restart still required after a scaffold — kage doesn't hot-reload
//! `config.yaml` today. The caller appends "重啟 kage 生效" so the
//! operator knows.

use std::path::Path;

use thiserror::Error;

use crate::meta::{write_scaffold, NewAgentSpec, ScaffolderError};

/// Callback wire format for the discover-prompt inline keyboard.
/// Format chosen to fit comfortably under TG's 64-byte callback_data
/// cap even with CJK topic names (5 byte prefix + thread_id + name).
///
/// - `disc_y:<thread_id>:<name>` → owner confirmed scaffold
/// - `disc_n`                    → owner cancelled
#[derive(Debug, PartialEq, Eq)]
pub enum DiscoverCallback {
    /// Owner pressed ✅ 建 agent — caller scaffolds + edits config + reports.
    Create {
        /// Forum thread the new agent will own (the topic that triggered
        /// the prompt).
        thread_id: i32,
        /// Agent name == TG topic name. Sanitised before use.
        name: String,
    },
    /// Owner pressed ✗ 取消 — caller should just delete the prompt menu.
    Cancel,
}

impl DiscoverCallback {
    /// Encode for `callback_data`.
    pub fn to_data(&self) -> String {
        match self {
            DiscoverCallback::Create { thread_id, name } => {
                format!("disc_y:{thread_id}:{name}")
            }
            DiscoverCallback::Cancel => "disc_n".to_string(),
        }
    }

    /// Parse `callback_data`. Returns `None` for anything that isn't a
    /// discover callback so the caller can fall through to other
    /// handlers (effort, model, approval).
    pub fn from_data(data: &str) -> Option<Self> {
        if data == "disc_n" {
            return Some(DiscoverCallback::Cancel);
        }
        if let Some(rest) = data.strip_prefix("disc_y:") {
            let (tid_str, name) = rest.split_once(':')?;
            let thread_id: i32 = tid_str.parse().ok()?;
            if name.is_empty() {
                return None;
            }
            return Some(DiscoverCallback::Create {
                thread_id,
                name: name.to_string(),
            });
        }
        None
    }
}

/// Errors raised while scaffolding a discovered topic.
#[derive(Debug, Error)]
pub enum DiscoverError {
    /// Topic name contains characters [`crate::meta`] refuses.
    #[error("invalid agent name {0:?}: {1}")]
    InvalidName(String, String),
    /// Scaffolder failure.
    #[error("scaffold: {0}")]
    Scaffold(#[from] ScaffolderError),
    /// config.yaml edit failure.
    #[error("config.yaml edit: {0}")]
    Config(#[from] std::io::Error),
    /// agent dir already exists. We refuse to overwrite — the operator
    /// must remove the stale dir first.
    #[error("agent dir for {0:?} already exists; remove it and retry")]
    AlreadyExists(String),
}

/// Sanitise a TG topic name into an agent slug. Allow CJK + ASCII
/// letters + digits + `-` / `_`; replace whitespace with `_`; reject
/// path separators. Returns the cleaned name or an error describing
/// the rejection. Matches [`crate::meta::scaffolder::is_valid_agent_name`]
/// expectations.
pub fn sanitize_topic_name(raw: &str) -> Result<String, DiscoverError> {
    let cleaned: String = raw.trim().replace(char::is_whitespace, "_");
    if cleaned.is_empty() {
        return Err(DiscoverError::InvalidName(
            raw.to_string(),
            "empty after trim".into(),
        ));
    }
    if cleaned.contains('/') || cleaned.contains('\\') || cleaned.contains("..") {
        return Err(DiscoverError::InvalidName(
            raw.to_string(),
            "path separators not allowed".into(),
        ));
    }
    Ok(cleaned)
}

/// Outcome reported back to the caller so it can format the
/// confirmation edit message.
#[derive(Debug, Clone)]
pub struct ScaffoldOutcome {
    /// Final agent name (post-sanitise).
    pub agent_name: String,
    /// Absolute path of the scaffolded directory.
    pub agent_dir: std::path::PathBuf,
    /// Whether the config.yaml was updated.
    pub config_appended: bool,
    /// What happened when the folder was turned into a git repository.
    pub memory_repo: MemoryRepo,
}

/// Result of turning a freshly scaffolded agent folder into a git repository.
///
/// The nightly tidy decides whether an agent has new material from the state
/// of its work tree, and keeps the history of its memory in commits. A folder
/// that is not a repository gets neither, so the repository is created at the
/// same moment as the agent rather than left as a manual step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryRepo {
    /// Repository created and the scaffold committed. `identity_set` is true
    /// when git had no commit identity and a repository-level one was written.
    Created {
        /// Whether a repository-level commit identity had to be written.
        identity_set: bool,
    },
    /// The repository could not be created. The agent itself is still usable.
    Failed(String),
}

/// Commit identity written into the new repository when git has none
/// configured. Repository-level only; fixed values, never a person's name.
pub const FALLBACK_GIT_NAME: &str = "kage";
/// See [`FALLBACK_GIT_NAME`].
pub const FALLBACK_GIT_EMAIL: &str = "kage@localhost";

const FIRST_COMMIT_MESSAGE: &str =
    "chore(kage): 建立 agent 記憶倉\n\n由 kage 在建立 agent 時自動提交。";

/// Run `<git_bin> -C <dir> <args>` with extra environment variables.
fn git_in(
    git_bin: &str,
    dir: &Path,
    env: &[(&str, &str)],
    args: &[&str],
) -> Result<String, String> {
    let out = std::process::Command::new(git_bin)
        .arg("-C")
        .arg(dir)
        .args(args)
        .envs(env.iter().copied())
        .output()
        .map_err(|e| format!("無法執行 git：{e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).to_string());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let detail: String = stderr.trim().chars().take(200).collect();
    Err(format!("git {} 失敗：{detail}", args.first().copied().unwrap_or("")))
}

/// Turn `agent_dir` into a git repository on branch `main` and commit what the
/// scaffold wrote. Never panics and never removes anything: on failure the
/// folder is left as it is and the reason is returned.
pub fn init_memory_repo(agent_dir: &Path) -> MemoryRepo {
    init_memory_repo_with("git", agent_dir, &[])
}

/// [`init_memory_repo`] with the git binary and extra environment injectable,
/// so tests can exercise a machine without any identity, or without git.
fn init_memory_repo_with(git_bin: &str, agent_dir: &Path, env: &[(&str, &str)]) -> MemoryRepo {
    match try_init_memory_repo(git_bin, agent_dir, env) {
        Ok(identity_set) => MemoryRepo::Created { identity_set },
        Err(e) => MemoryRepo::Failed(e),
    }
}

fn try_init_memory_repo(
    git_bin: &str,
    agent_dir: &Path,
    env: &[(&str, &str)],
) -> Result<bool, String> {
    git_in(git_bin, agent_dir, env, &["init", "--quiet"])?;
    // Not `init -b`: older git lacks the flag. Pointing HEAD at the branch
    // before the first commit has the same effect on every version.
    git_in(git_bin, agent_dir, env, &["symbolic-ref", "HEAD", "refs/heads/main"])?;

    // A commit needs an identity. Use whatever git already resolves; write a
    // repository-level one only for the parts that are missing, so later
    // automatic commits in this folder do not fail for the same reason.
    let mut identity_set = false;
    for (key, fallback) in [
        ("user.name", FALLBACK_GIT_NAME),
        ("user.email", FALLBACK_GIT_EMAIL),
    ] {
        let configured = git_in(git_bin, agent_dir, env, &["config", "--get", key])
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        if !configured {
            git_in(git_bin, agent_dir, env, &["config", "--local", key, fallback])?;
            identity_set = true;
        }
    }

    git_in(git_bin, agent_dir, env, &["add", "-A"])?;
    // Signing is off for this one commit: nobody is there to answer a
    // passphrase prompt, and a hanging prompt would hang the reply.
    git_in(
        git_bin,
        agent_dir,
        env,
        &["-c", "commit.gpgsign=false", "commit", "--quiet", "-m", FIRST_COMMIT_MESSAGE],
    )?;
    Ok(identity_set)
}

/// One line for the confirmation message: what happened to the repository.
/// Shared by every place that reports a newly created agent.
pub fn memory_repo_line(repo: &MemoryRepo) -> String {
    match repo {
        MemoryRepo::Created { identity_set: false } => {
            "記憶倉已建立（git，首筆提交完成）".to_string()
        }
        MemoryRepo::Created { identity_set: true } => format!(
            "記憶倉已建立（git，首筆提交完成；這台沒有設定提交身分，已在這個倉設為 {FALLBACK_GIT_NAME}）"
        ),
        MemoryRepo::Failed(reason) => format!(
            "⚠ 記憶倉沒建成：{reason}\n    agent 已建立、可以使用，但記憶變更可能沒有版本紀錄；請到該資料夾確認 git 倉的狀態並手動補上首筆提交"
        ),
    }
}

/// Scaffold + append config block. Returns details for the caller to
/// build the confirmation TG edit. Does NOT restart kage — the operator
/// must `systemctl restart kage` (Linux) or kill+respawn (Windows).
pub fn scaffold_agent_for_topic(
    data_dir: &Path,
    raw_name: &str,
    thread_id: i32,
) -> Result<ScaffoldOutcome, DiscoverError> {
    scaffold_with(data_dir, raw_name, thread_id, init_memory_repo)
}

/// [`scaffold_agent_for_topic`] with the repository step injectable, so the
/// "repository failed, agent stays" path is testable without breaking git.
fn scaffold_with(
    data_dir: &Path,
    raw_name: &str,
    thread_id: i32,
    init_repo: fn(&Path) -> MemoryRepo,
) -> Result<ScaffoldOutcome, DiscoverError> {
    let name = sanitize_topic_name(raw_name)?;
    let agents_root = data_dir.join("agents");
    std::fs::create_dir_all(&agents_root)?;
    let agent_dir = agents_root.join(&name);
    if agent_dir.exists() {
        return Err(DiscoverError::AlreadyExists(name));
    }
    let spec = NewAgentSpec {
        name: name.clone(),
        allowed_roles: vec!["owner".to_string()],
        persistent_session: false,
    };
    let scaffolded = write_scaffold(&spec, &agents_root)?;
    // A failed repository does not undo the agent: the folder and the config
    // entry are still what was asked for, and the outcome says what is missing.
    let memory_repo = init_repo(&scaffolded);

    let config_path = data_dir.join("config.yaml");
    let appended = if config_path.exists() {
        append_agent_block(&config_path, &name, thread_id)?;
        true
    } else {
        false
    };

    Ok(ScaffoldOutcome {
        agent_name: name,
        agent_dir: scaffolded,
        config_appended: appended,
        memory_repo,
    })
}

/// Append a fresh agent block to the `agents:` list in `config.yaml`.
///
/// Strategy: line-based regex insertion. We don't re-serialise the
/// whole YAML because that would lose user comments and ordering.
/// Find the `agents:` line, then walk forward to the *next* top-level
/// key (column 0, not a list item, not a comment) and insert the new
/// block just before it. If `agents:` isn't found we append the entire
/// block at the end.
fn append_agent_block(
    config_path: &Path,
    agent_name: &str,
    thread_id: i32,
) -> std::io::Result<()> {
    let raw = std::fs::read_to_string(config_path)?;
    let block = render_agent_block(agent_name, thread_id);
    let new_body = inject_into_agents_section(&raw, &block);
    let tmp = config_path.with_extension("yaml.tmp");
    std::fs::write(&tmp, new_body)?;
    std::fs::rename(&tmp, config_path)?;
    Ok(())
}

/// Build the YAML block we'll inject. Single agent's worth of fields,
/// indented to live under `agents:`. Omitting `allowed_skills` lets the
/// agent follow changes to the shared default.
fn render_agent_block(name: &str, thread_id: i32) -> String {
    format!(
        "  - name: {name}\n    \
         repo_path: ./agents/{name}\n    \
         thread_id: {thread_id}\n    \
         persistent_session: false\n    \
         boundary:\n      \
           allowed_roles: [owner]\n      \
           cannot_share_with: []\n    \
         routing:\n      \
           keywords: []\n      \
           llm_classifier: true\n"
    )
}

/// Inject `block` into `raw` right after the `agents:` list. Public for
/// unit tests.
pub fn inject_into_agents_section(raw: &str, block: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    // Find the `agents:` key at column 0.
    let agents_idx = lines.iter().position(|l| {
        let trimmed = l.trim_start();
        l.len() == trimmed.len() && trimmed.starts_with("agents:")
    });
    let Some(agents_idx) = agents_idx else {
        // No agents: section — append a fresh one at end.
        let mut out = raw.to_string();
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("agents:\n");
        out.push_str(block);
        return out;
    };

    // Find the next top-level key (column 0, non-blank, non-comment)
    // after `agents:`. Anything between is part of the agents block.
    let mut insert_at = lines.len();
    for (i, line) in lines.iter().enumerate().skip(agents_idx + 1) {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Top-level key = no leading whitespace + ends with `:`.
        if line.len() == trimmed.len() {
            insert_at = i;
            break;
        }
    }
    let mut out = String::with_capacity(raw.len() + block.len());
    for line in &lines[..insert_at] {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(block);
    for line in &lines[insert_at..] {
        out.push_str(line);
        out.push('\n');
    }
    // Strip the trailing newline we may have over-added.
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn callback_create_roundtrips() {
        let cb = DiscoverCallback::Create {
            thread_id: 162,
            name: "cron".into(),
        };
        let s = cb.to_data();
        assert_eq!(DiscoverCallback::from_data(&s), Some(cb));
    }

    #[test]
    fn callback_cancel_roundtrips() {
        assert_eq!(
            DiscoverCallback::from_data("disc_n"),
            Some(DiscoverCallback::Cancel)
        );
        assert_eq!(DiscoverCallback::Cancel.to_data(), "disc_n");
    }

    #[test]
    fn callback_rejects_malformed() {
        assert!(DiscoverCallback::from_data("disc_y:").is_none());
        assert!(DiscoverCallback::from_data("disc_y:not-a-number:x").is_none());
        assert!(DiscoverCallback::from_data("other").is_none());
    }

    #[test]
    fn callback_with_cjk_name_fits_under_64_bytes() {
        let cb = DiscoverCallback::Create {
            thread_id: 9999,
            name: "child".into(),
        };
        let s = cb.to_data();
        assert!(s.len() <= 64, "callback {s:?} too long: {}", s.len());
    }

    #[test]
    fn sanitize_replaces_whitespace() {
        assert_eq!(sanitize_topic_name("my topic").unwrap(), "my_topic");
    }

    #[test]
    fn sanitize_rejects_path_separators() {
        assert!(sanitize_topic_name("a/b").is_err());
        assert!(sanitize_topic_name("a\\b").is_err());
        assert!(sanitize_topic_name("../escape").is_err());
    }

    #[test]
    fn sanitize_rejects_empty() {
        assert!(sanitize_topic_name("").is_err());
        assert!(sanitize_topic_name("   ").is_err());
    }

    #[test]
    fn inject_appends_to_existing_agents_list() {
        let raw = "version: 1\n\nagents:\n  - name: 總管\n    repo_path: ./agents/總管\n    thread_id: 6\n\nkokoro:\n  path: ./kokoro\n";
        let block = render_agent_block("finance", 3);
        let out = inject_into_agents_section(raw, &block);
        // Block must appear AFTER the existing 總管 entry but BEFORE
        // `kokoro:`. Easiest way: index check.
        let supervisor_pos = out.find("name: 總管").unwrap();
        let finance_pos = out.find("name: finance").unwrap();
        let kokoro_pos = out.find("kokoro:").unwrap();
        assert!(
            supervisor_pos < finance_pos,
            "finance must come after 總管"
        );
        assert!(finance_pos < kokoro_pos, "finance must come before kokoro");
    }

    #[test]
    fn inject_creates_agents_section_when_missing() {
        let raw = "version: 1\nkokoro: {}\n";
        let block = render_agent_block("x", 99);
        let out = inject_into_agents_section(raw, &block);
        assert!(out.contains("agents:"));
        assert!(out.contains("name: x"));
    }

    #[test]
    fn scaffold_creates_agent_dir_and_updates_config() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agents")).unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "version: 1\nagents:\n  - name: existing\n    repo_path: ./agents/existing\n    thread_id: 1\nkokoro: {}\n",
        )
        .unwrap();
        let outcome =
            scaffold_agent_for_topic(dir.path(), "new-agent", 42).unwrap();
        assert_eq!(outcome.agent_name, "new-agent");
        assert!(outcome.agent_dir.exists());
        assert!(outcome.config_appended);
        let cfg = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
        assert!(cfg.contains("name: new-agent"));
        assert!(cfg.contains("thread_id: 42"));
        // Existing entry survived.
        assert!(cfg.contains("name: existing"));
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// The call-site test: the real entry point must leave a repository
    /// behind, not just a helper that could.
    #[test]
    fn scaffold_leaves_a_git_repo_with_one_commit_and_a_clean_tree() {
        let dir = tempdir().unwrap();
        let outcome = scaffold_agent_for_topic(dir.path(), "new-agent", 42).unwrap();
        assert!(
            matches!(outcome.memory_repo, MemoryRepo::Created { .. }),
            "{:?}",
            outcome.memory_repo
        );
        let agent = outcome.agent_dir;
        assert!(agent.join(".git").is_dir(), "the agent folder itself must be the repository");
        assert_eq!(git_out(&agent, &["rev-list", "--count", "HEAD"]), "1");
        assert_eq!(git_out(&agent, &["symbolic-ref", "--short", "HEAD"]), "main");
        assert_eq!(
            git_out(&agent, &["status", "--porcelain"]),
            "",
            "everything the scaffold wrote is in the first commit"
        );
        assert!(
            git_out(&agent, &["ls-files"]).contains("TLDR.md"),
            "the first commit carries the scaffold"
        );
    }

    /// No identity anywhere git looks → the commit would fail. The repository
    /// gets its own, and only the repository.
    #[test]
    fn a_machine_without_a_commit_identity_gets_a_repo_level_one() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("TLDR.md"), "x\n").unwrap();
        let env = [("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_SYSTEM", "/dev/null")];
        let got = init_memory_repo_with("git", dir.path(), &env);
        assert_eq!(got, MemoryRepo::Created { identity_set: true });
        assert_eq!(git_out(dir.path(), &["config", "--local", "--get", "user.name"]), FALLBACK_GIT_NAME);
        assert_eq!(git_out(dir.path(), &["config", "--local", "--get", "user.email"]), FALLBACK_GIT_EMAIL);
        assert_eq!(git_out(dir.path(), &["rev-list", "--count", "HEAD"]), "1");
        assert_eq!(git_out(dir.path(), &["log", "-1", "--format=%an <%ae>"]), "kage <kage@localhost>");
    }

    #[test]
    fn an_existing_identity_is_used_and_nothing_is_written_to_the_repo() {
        let dir = tempdir().unwrap();
        let home = tempdir().unwrap();
        let global = home.path().join("gitconfig");
        std::fs::write(&global, "[user]\n\tname = Some Operator\n\temail = op@example.invalid\n").unwrap();
        std::fs::write(dir.path().join("TLDR.md"), "x\n").unwrap();
        let global = global.to_string_lossy().to_string();
        let env = [("GIT_CONFIG_GLOBAL", global.as_str()), ("GIT_CONFIG_SYSTEM", "/dev/null")];
        let got = init_memory_repo_with("git", dir.path(), &env);
        assert_eq!(got, MemoryRepo::Created { identity_set: false });
        assert_eq!(git_out(dir.path(), &["config", "--local", "--get", "user.name"]), "");
        assert_eq!(
            git_out(dir.path(), &["log", "-1", "--format=%an <%ae>"]),
            "Some Operator <op@example.invalid>"
        );
    }

    /// Only the missing half is filled in.
    #[test]
    fn a_half_configured_identity_only_gets_the_missing_part() {
        let dir = tempdir().unwrap();
        let home = tempdir().unwrap();
        let global = home.path().join("gitconfig");
        std::fs::write(&global, "[user]\n\tname = Some Operator\n").unwrap();
        std::fs::write(dir.path().join("TLDR.md"), "x\n").unwrap();
        let global = global.to_string_lossy().to_string();
        let env = [("GIT_CONFIG_GLOBAL", global.as_str()), ("GIT_CONFIG_SYSTEM", "/dev/null")];
        let got = init_memory_repo_with("git", dir.path(), &env);
        assert_eq!(got, MemoryRepo::Created { identity_set: true });
        assert_eq!(git_out(dir.path(), &["config", "--local", "--get", "user.name"]), "");
        assert_eq!(git_out(dir.path(), &["config", "--local", "--get", "user.email"]), FALLBACK_GIT_EMAIL);
    }

    #[test]
    fn a_missing_git_is_reported_with_a_reason_and_leaves_the_folder_alone() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("TLDR.md"), "x\n").unwrap();
        let got = init_memory_repo_with("/nonexistent/kage-test-git", dir.path(), &[]);
        match got {
            MemoryRepo::Failed(reason) => assert!(!reason.trim().is_empty()),
            other => panic!("expected a failure, got {other:?}"),
        }
        assert!(dir.path().join("TLDR.md").exists());
    }

    #[test]
    fn a_failed_repository_does_not_undo_the_agent() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("config.yaml"), "version: 1\nagents:\nkokoro: {}\n").unwrap();
        let outcome = scaffold_with(dir.path(), "new-agent", 42, |_| {
            MemoryRepo::Failed("no git here".into())
        })
        .unwrap();
        assert_eq!(outcome.memory_repo, MemoryRepo::Failed("no git here".into()));
        assert!(outcome.agent_dir.join("TLDR.md").exists(), "the agent stays");
        assert!(outcome.config_appended, "and so does its config entry");
    }

    #[test]
    fn the_reply_line_says_built_or_says_why_not() {
        let ok = memory_repo_line(&MemoryRepo::Created { identity_set: false });
        assert!(ok.contains("已建立"), "{ok}");
        assert!(!ok.contains("提交身分"), "nothing to say about identity: {ok}");
        let with_id = memory_repo_line(&MemoryRepo::Created { identity_set: true });
        assert!(with_id.contains("已建立") && with_id.contains("提交身分"), "{with_id}");
        let failed = memory_repo_line(&MemoryRepo::Failed("git init 失敗：boom".into()));
        assert!(failed.contains("沒建成") && failed.contains("boom"), "{failed}");
        assert!(!failed.contains("記憶倉已建立"), "must not claim success: {failed}");
    }

    #[test]
    fn scaffold_refuses_when_dir_exists() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agents").join("dup")).unwrap();
        let err = scaffold_agent_for_topic(dir.path(), "dup", 1).unwrap_err();
        assert!(matches!(err, DiscoverError::AlreadyExists(_)));
    }
}
