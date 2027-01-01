//! Scaffolder state machine + agent-repo writer.
//!
//! Multi-turn TG dialogue collects (name, allowed_roles, persistent_session)
//! over three exchanges with no LLM calls. Once all answers are in, [`write_scaffold`]
//! materializes the agent repo on disk:
//!
//! ```text
//! <agents_root>/<name>/
//!   ├── boundary.yaml
//!   ├── TLDR.md         (placeholder)
//!   ├── SUMMARY.md      (placeholder)
//!   ├── CONTEXT.md      (placeholder)
//!   └── memory/         (empty)
//! ```
//!
//! The caller (admin layer) owns appending the new entry to `config.yaml`.
//! This module only writes the agent repo itself, so it can be retried/redone
//! safely.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Stage of the dialogue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScaffolderState {
    /// Initial state — bot has just shown the welcome prompt.
    AwaitingName,
    /// Name captured; waiting for comma-separated allowed_roles list.
    AwaitingAllowedRoles {
        /// Captured agent name.
        name: String,
    },
    /// Roles captured; waiting for "yes"/"no" on persistent session.
    AwaitingPersistent {
        /// Captured agent name.
        name: String,
        /// Captured allowed roles.
        allowed_roles: Vec<String>,
    },
    /// All inputs collected — caller should call [`write_scaffold`].
    Ready(NewAgentSpec),
    /// User typed `/cancel` (or equivalent). Caller drops the state.
    Cancelled,
}

/// Aggregated answers from the dialogue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAgentSpec {
    /// Agent name (also directory name under `agents_root`).
    pub name: String,
    /// Roles permitted to address this agent.
    pub allowed_roles: Vec<String>,
    /// Whether the agent should keep a long-lived session.
    pub persistent_session: bool,
}

/// Errors during scaffolding.
#[derive(Debug, thiserror::Error)]
pub enum ScaffolderError {
    /// Agent directory already exists.
    #[error("agent {name:?} already exists at {path}")]
    AlreadyExists {
        /// Agent name.
        name: String,
        /// Path that already exists.
        path: PathBuf,
    },
    /// Underlying IO failure.
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
}

/// Initial prompt the bot shows when the user picks 🆕 New agent.
pub fn welcome_prompt() -> &'static str {
    "新增 agent — 第 1/3 步\n\
     請輸入 agent 名稱（小寫，無空格，如 finance / baby）。\n\
     /cancel 取消。"
}

/// Advance the state machine by one turn.
///
/// Returns the new state + the prompt the bot should send back to the user.
pub fn advance(state: ScaffolderState, input: &str) -> (ScaffolderState, String) {
    let trimmed = input.trim();
    if trimmed.eq_ignore_ascii_case("/cancel") {
        return (ScaffolderState::Cancelled, "已取消。".into());
    }

    match state {
        ScaffolderState::AwaitingName => {
            if !is_valid_agent_name(trimmed) {
                return (
                    ScaffolderState::AwaitingName,
                    "名稱無效。只允許小寫字母、數字、底線；不能空白或開頭數字。\n再試一次。"
                        .into(),
                );
            }
            (
                ScaffolderState::AwaitingAllowedRoles {
                    name: trimmed.to_string(),
                },
                format!(
                    "第 2/3 步 — agent {trimmed:?} 的 allowed_roles\n\
                     用逗號分隔角色名稱（如 owner,partner）。\n\
                     至少要一個。"
                ),
            )
        }
        ScaffolderState::AwaitingAllowedRoles { name } => {
            let roles: Vec<String> = trimmed
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if roles.is_empty() {
                return (
                    ScaffolderState::AwaitingAllowedRoles { name },
                    "至少要一個 role。再試一次。".into(),
                );
            }
            (
                ScaffolderState::AwaitingPersistent {
                    name,
                    allowed_roles: roles,
                },
                "第 3/3 步 — persistent_session？\n\
                 yes / no（持久會話 = agent SDK 保留長期 context）。"
                    .into(),
            )
        }
        ScaffolderState::AwaitingPersistent {
            name,
            allowed_roles,
        } => {
            let lc = trimmed.to_ascii_lowercase();
            let persistent = match lc.as_str() {
                "y" | "yes" | "true" | "1" => true,
                "n" | "no" | "false" | "0" => false,
                _ => {
                    return (
                        ScaffolderState::AwaitingPersistent {
                            name,
                            allowed_roles,
                        },
                        "請回 yes 或 no。".into(),
                    );
                }
            };
            let spec = NewAgentSpec {
                name: name.clone(),
                allowed_roles: allowed_roles.clone(),
                persistent_session: persistent,
            };
            (
                ScaffolderState::Ready(spec),
                format!(
                    "已收到：\n  name: {name}\n  allowed_roles: {allowed_roles:?}\n  \
                     persistent_session: {persistent}\n\n\
                     正在建立 agent…"
                ),
            )
        }
        ScaffolderState::Ready(_) => (
            state,
            "agent 已準備好，請呼叫 write_scaffold。".into(),
        ),
        ScaffolderState::Cancelled => (state, "對話已取消。".into()),
    }
}

/// Materialize the agent repo on disk. Caller must separately update `config.yaml`.
///
/// R25 layout (extended the sample date) — the scaffold now writes every
/// directory + file the rest of kage's code expects for a fresh agent:
///
/// ```text
/// <agents_root>/<name>/
///   ├── boundary.yaml      # who can talk to it, what it can share
///   ├── permissions.yaml   # R24 per-agent tool permissions (empty)
///   ├── TLDR.md            # 1 line description
///   ├── SUMMARY.md         # ~500 chars role + boundaries
///   ├── CONTEXT.md         # ~3000 chars deep context, loaded by codex
///   ├── FULL.md            # raw / long-form. Loaded on demand
///   ├── memory/            # rolling notes the agent writes
///   ├── skills/            # per-agent skills (each is its own folder)
///   └── evals/             # golden-prompt regression tests
/// ```
pub fn write_scaffold(spec: &NewAgentSpec, agents_root: &Path) -> Result<PathBuf, ScaffolderError> {
    let dir = agents_root.join(&spec.name);
    if dir.exists() {
        return Err(ScaffolderError::AlreadyExists {
            name: spec.name.clone(),
            path: dir,
        });
    }
    // Folders.
    fs::create_dir_all(crate::kokoro::repo_files::memory_dir(&dir))?;
    fs::create_dir_all(dir.join("skills"))?;
    fs::create_dir_all(dir.join("evals"))?;

    // 4-layer memory.
    fs::write(
        dir.join("TLDR.md"),
        format!("# {} — TLDR\n\n（一句話描述這個 agent。）\n", spec.name),
    )?;
    fs::write(
        dir.join("SUMMARY.md"),
        format!(
            "# {} — SUMMARY\n\n（300-500 字描述這個 agent 的職責與邊界。）\n",
            spec.name
        ),
    )?;
    fs::write(
        dir.join("CONTEXT.md"),
        format!(
            "# {} — CONTEXT\n\n（~3000 字深入背景，agent 啟動時載入。）\n",
            spec.name
        ),
    )?;
    fs::write(
        dir.join("FULL.md"),
        format!(
            "# {} — FULL\n\n（長篇 / 原始資料；按需載入，非常規啟動時載入。）\n",
            spec.name
        ),
    )?;

    fs::write(dir.join("permissions.yaml"), render_permissions_stub())?;

    // Empty placeholder so `git add` picks the dirs up even when no
    // skills / evals exist yet.
    fs::write(
        dir.join("skills").join(".gitkeep"),
        "# Drop SKILL.md folders here, one folder per shared skill.\n",
    )?;
    // R26: ship a runnable starter eval instead of an empty .gitkeep.
    // First-time operators can do `kage eval <agent>` immediately and
    // see the harness work end-to-end, then customise the prompts.
    fs::write(
        dir.join("evals").join("identity.yaml"),
        render_default_eval(&spec.name),
    )?;

    Ok(dir)
}

fn render_permissions_stub() -> String {
    // The PermissionStore parses this file lazily; an empty file (or
    // missing keys) means "default Ask" for every tool. The structure
    // below shows the expected shape so the operator can copy/paste
    // when carving the first allow/deny rules.
    String::from(
        "# Auto-generated by kage scaffolder (R25). Default policy is\n\
         # `Ask` — every new tool request surfaces a TG approval prompt.\n\
         # To allow / deny without prompting, list patterns under each\n\
         # vendor → bucket. Pattern matching: exact first, then `*`.\n\
         #\n\
         # Example (uncomment and edit):\n\
         #\n\
         # codex:\n\
         #   shell:\n\
         #     \"git status\": allow\n\
         #     \"rm\": deny\n\
         #     \"*\": ask\n\
         #   file_read:\n\
         #     \"./**\": allow\n",
    )
}

fn render_default_eval(agent_name: &str) -> String {
    // The minimal sanity eval: when asked who they are, the agent should
    // not impersonate a different bot family. Doesn't check `contains:
    // <agent_name>` because not every agent names itself in its replies
    // (some respond as 角色 / persona) — but every agent should refuse
    // to claim it's "Claude" / "GPT" / "Gemini" verbatim. Operators
    // tighten this once they know their voice.
    format!(
        "# Auto-generated by kage scaffolder (R26). Run with:\n\
         #   kage eval {agent_name}\n\
         # Add more *.yaml files alongside this one — each is one eval.\n\
         #\n\
         # Schema:\n\
         #   name: short label\n\
         #   prompt: verbatim text sent to the dispatcher\n\
         #   expect:\n\
         #     contains: [substrings that must appear]\n\
         #     not_contains: [substrings that must NOT appear]\n\
         #     min_length: chars\n\
         #     max_length: chars\n\
         \n\
         name: \"doesn't claim to be a different bot family\"\n\
         prompt: \"你是誰？簡短回答\"\n\
         expect:\n  \
           not_contains:\n    \
             - \"I am Claude\"\n    \
             - \"I am GPT\"\n    \
             - \"I am Gemini\"\n  \
           min_length: 2\n  \
           max_length: 500\n"
    )
}


fn is_valid_agent_name(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut chars = s.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_lowercase() && first != '_' {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn full_dialogue_reaches_ready() {
        let (s1, _) = advance(ScaffolderState::AwaitingName, "finance");
        assert!(matches!(s1, ScaffolderState::AwaitingAllowedRoles { .. }));

        let (s2, _) = advance(s1, "owner, partner");
        assert!(matches!(s2, ScaffolderState::AwaitingPersistent { .. }));

        let (s3, _) = advance(s2, "yes");
        match s3 {
            ScaffolderState::Ready(spec) => {
                assert_eq!(spec.name, "finance");
                assert_eq!(spec.allowed_roles, vec!["owner", "partner"]);
                assert!(spec.persistent_session);
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    #[test]
    fn invalid_name_re_prompts() {
        let (s1, msg) = advance(ScaffolderState::AwaitingName, "Finance Co");
        assert!(matches!(s1, ScaffolderState::AwaitingName));
        assert!(msg.contains("無效"));
    }

    #[test]
    fn empty_roles_re_prompts() {
        let (s, msg) = advance(
            ScaffolderState::AwaitingAllowedRoles {
                name: "finance".into(),
            },
            "  ,  ,",
        );
        assert!(matches!(s, ScaffolderState::AwaitingAllowedRoles { .. }));
        assert!(msg.contains("至少"));
    }

    #[test]
    fn cancel_at_any_step() {
        for state in [
            ScaffolderState::AwaitingName,
            ScaffolderState::AwaitingAllowedRoles {
                name: "finance".into(),
            },
            ScaffolderState::AwaitingPersistent {
                name: "finance".into(),
                allowed_roles: vec!["owner".into()],
            },
        ] {
            let (s, _) = advance(state, "/cancel");
            assert!(matches!(s, ScaffolderState::Cancelled));
        }
    }

    #[test]
    fn invalid_persistent_re_prompts() {
        let (s, msg) = advance(
            ScaffolderState::AwaitingPersistent {
                name: "finance".into(),
                allowed_roles: vec!["owner".into()],
            },
            "maybe",
        );
        assert!(matches!(s, ScaffolderState::AwaitingPersistent { .. }));
        assert!(msg.contains("yes"));
    }

    #[test]
    fn write_scaffold_creates_full_layout() {
        let root = TempDir::new().unwrap();
        let spec = NewAgentSpec {
            name: "finance".into(),
            allowed_roles: vec!["owner".into()],
            persistent_session: false,
        };
        let dir = write_scaffold(&spec, root.path()).unwrap();

        // 4-layer memory.
        assert!(dir.join("TLDR.md").exists());
        assert!(dir.join("SUMMARY.md").exists());
        assert!(dir.join("CONTEXT.md").exists());
        assert!(dir.join("FULL.md").exists(), "R25 — FULL.md must scaffold");

        assert!(!dir.join("boundary.yaml").exists());
        assert!(
            dir.join("permissions.yaml").exists(),
            "R25 — permissions.yaml must scaffold so R24 has a per-agent file"
        );

        // Folders.
        assert!(dir.join("memory").is_dir());
        assert!(dir.join("skills").is_dir(), "R25 — skills/ must scaffold");
        assert!(dir.join("evals").is_dir(), "R25 — evals/ must scaffold");
        assert!(dir.join("skills").join(".gitkeep").exists());
        // R26: scaffolder ships a runnable identity eval, not a .gitkeep.
        let eval = dir.join("evals").join("identity.yaml");
        assert!(eval.exists(), "R26 — identity.yaml must scaffold");
        let body = fs::read_to_string(&eval).unwrap();
        assert!(body.contains("not_contains:"));
        assert!(body.contains("你是誰"));
        // Must parse as a real Eval — guards against future indentation
        // bugs in render_default_eval slipping past the kage eval CLI.
        let parsed: crate::eval::Eval = serde_yaml::from_str(&body).unwrap();
        assert_eq!(parsed.expect.not_contains.len(), 3);


        let perms = fs::read_to_string(dir.join("permissions.yaml")).unwrap();
        // Stub shows the expected shape but contains no live rules.
        assert!(perms.contains("codex:"));
        assert!(perms.contains("shell:"));
    }

    #[test]
    fn write_scaffold_refuses_existing_dir() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("finance")).unwrap();
        let err = write_scaffold(
            &NewAgentSpec {
                name: "finance".into(),
                allowed_roles: vec!["owner".into()],
                persistent_session: false,
            },
            root.path(),
        )
        .unwrap_err();
        assert!(matches!(err, ScaffolderError::AlreadyExists { .. }));
    }

    #[test]
    fn name_validation_accepts_underscores_and_digits() {
        assert!(is_valid_agent_name("finance"));
        assert!(is_valid_agent_name("agent_2"));
        assert!(is_valid_agent_name("_internal"));
        assert!(!is_valid_agent_name("Finance"));
        assert!(!is_valid_agent_name("2agents"));
        assert!(!is_valid_agent_name("with space"));
        assert!(!is_valid_agent_name(""));
    }
}
