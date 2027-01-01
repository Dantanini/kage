//! Codex CLI dispatcher — uses Owner's ChatGPT subscription, no API key.
//!
//! Two modes per agent:
//!
//! - **ephemeral** (`persistent_session: false`): spawns
//!   `codex exec --skip-git-repo-check --ephemeral -s SANDBOX -o FILE PROMPT`
//!   — every turn is a fresh conversation, nothing written to disk. Right for
//!   classifiers and reviewers (short, independent calls).
//!
//! - **persistent** (`persistent_session: true`): on first call spawns plain
//!   `codex exec` (no `--ephemeral`) so codex writes the session to disk; on
//!   subsequent calls spawns `codex exec resume --last` which picks the most
//!   recent session in the agent's CWD (= this agent's last session, because
//!   each agent has its own `repo_path`). Falls back to a fresh
//!   non-ephemeral exec if `resume --last` errors out (e.g. session file
//!   purged). The deterministic per-agent UUID approach used for claude
//!   would need codex to accept `--session-id`, which it doesn't yet — so
//!   we use CWD-scoped `--last` instead.
//!
//! Reads the agent's reply from the `-o` output file (cleaner than parsing
//! stdout, which interleaves progress + tool events).
//!
//! Codex has no `--system-prompt` flag, so we concatenate the system context
//! from the agent's TLDR + SUMMARY directly in front of the user message.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tracing::warn;

use crate::bot::vendor::Vendor;
use crate::config::DispatcherKind;
use crate::agents::LoadedAgent;
use crate::bot::dispatcher::{AgentDispatcher, AgentResponse, DispatchError, StreamingHandle};
use crate::bot::effort::EffortLevel;
use crate::kokoro::{self, Depth};

/// Map an [`EffortLevel`] to codex's `model_reasoning_effort` config value.
/// Codex CLI accepts: `minimal`, `low`, `medium`, `high`, `xhigh`. We pair
/// each level with the corresponding tier; L5 stays at `xhigh` because
/// codex does not expose anything higher today.
fn effort_to_codex_reasoning(level: EffortLevel) -> &'static str {
    match level {
        EffortLevel::L1 => "minimal",
        EffortLevel::L2 => "low",
        EffortLevel::L3 => "medium",
        EffortLevel::L4 => "high",
        EffortLevel::L5 => "xhigh",
    }
}

/// Marker file written under `<agent.repo_path>` when codex creates the
/// persistent session for an agent. Its presence flips subsequent dispatches
/// from "fresh exec" to "resume --last". File contents are unimportant —
/// only existence matters.
const CODEX_SESSION_MARKER: &str = crate::kokoro::repo_files::CODEX_SESSION_MARKER.rel;

fn codex_marker_path(repo: &Path) -> PathBuf {
    repo.join(CODEX_SESSION_MARKER)
}

/// Codex sandbox mode (matches `codex exec -s` values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    /// Read-only filesystem (default — safest).
    ReadOnly,
    /// Workspace-write (agent can write inside its repo).
    WorkspaceWrite,
    /// No sandbox (only use if outer environment is sandboxed).
    DangerFullAccess,
}

impl SandboxMode {
    fn as_arg(self) -> &'static str {
        match self {
            SandboxMode::ReadOnly => "read-only",
            SandboxMode::WorkspaceWrite => "workspace-write",
            SandboxMode::DangerFullAccess => "danger-full-access",
        }
    }
}

/// Real LLM dispatcher backed by the local `codex` CLI (subscription).
pub struct CodexCliDispatcher {
    /// Path to the `codex` binary (or just `"codex"` if on PATH).
    pub binary: PathBuf,
    /// Optional model override (`gpt-5`, `gpt-5-codex`, `o3` etc).
    pub model: Option<String>,
    /// Per-call timeout. Default [`Vendor::turn_limit`].
    pub call_timeout: Duration,
    /// Sandbox policy.
    pub sandbox: SandboxMode,
    pub config_default_model: Option<String>,
    pub roles: std::collections::HashMap<String, crate::config::RoleSpec>,
    pub sibling_agents: std::sync::Arc<Vec<crate::agents::LoadedAgent>>,
    /// #71: supervisor name — when current agent matches, the topology
    /// block omits the refusal rule (supervisor is cross-cutting).
    pub supervisor_agent_name: Option<String>,
}

impl CodexCliDispatcher {
    /// Build with sensible defaults — `codex` from PATH, no model override,
    /// 180s timeout, read-only sandbox. Reads `~/.codex/config.toml` once
    /// to learn what model codex will actually use when no `-m` override
    /// is supplied.
    pub fn new() -> Self {
        Self {
            binary: PathBuf::from("codex"),
            model: None,
            call_timeout: Vendor::turn_limit(DispatcherKind::Codex),
            sandbox: SandboxMode::ReadOnly,
            config_default_model: read_codex_default_model(&codex_config_path()),
            roles: std::collections::HashMap::new(),
            sibling_agents: std::sync::Arc::new(Vec::new()),
            supervisor_agent_name: None,
        }
    }

    /// Mention pipeline: inject roles so the combined prompt teaches
    /// the agent `{{mention:role}}` syntax + lists known users with
    /// IDs/usernames. Without this the agent writes plain `@someone`
    /// (which doesn't ping anyone) instead of the placeholder that
    /// kage post-processes into a real TG mention.
    pub fn with_roles(
        mut self,
        roles: std::collections::HashMap<String, crate::config::RoleSpec>,
    ) -> Self {
        self.roles = roles;
        self
    }

    /// #71: inject sibling-agents + supervisor name so each combined
    /// prompt teaches "who else exists" and the off-topic refusal
    /// rule. Plumbed from `services.agents` +
    /// `cfg.routing.supervisor_agent` in main.rs at boot.
    pub fn with_topology(
        mut self,
        agents: std::sync::Arc<Vec<crate::agents::LoadedAgent>>,
        supervisor_agent_name: Option<String>,
    ) -> Self {
        self.sibling_agents = agents;
        self.supervisor_agent_name = supervisor_agent_name;
        self
    }

    /// Override the binary path.
    pub fn with_binary(mut self, p: impl Into<PathBuf>) -> Self {
        self.binary = p.into();
        self
    }

    /// Override the model.
    pub fn with_model(mut self, m: impl Into<String>) -> Self {
        self.model = Some(m.into());
        self
    }

    /// Override the timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.call_timeout = t;
        self
    }

    /// Override the sandbox mode.
    pub fn with_sandbox(mut self, s: SandboxMode) -> Self {
        self.sandbox = s;
        self
    }

    /// Build the combined prompt (system context + user message). Codex has no
    /// `--system-prompt` flag, so we prepend it.
    /// Test seam for the cross-dispatcher requester-marker parity check
    /// (`tests/dispatcher_requester_parity.rs`). Same prompt builder, but the
    /// caller supplies the agent repo so the assertion works from an
    /// integration test.
    pub fn build_combined_prompt_for_test(
        &self,
        repo: &std::path::Path,
        source_role: &str,
        user_text: &str,
    ) -> String {
        let agent = LoadedAgent {
            handle: crate::agents::AgentHandle {
                name: "小綠隊".into(),
                repo_path: repo.to_path_buf(),
            },
            boundary: Default::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        };
        self.build_combined_prompt(&agent, source_role, user_text)
    }

    fn build_combined_prompt(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        user_text: &str,
    ) -> String {
        let mut s = String::with_capacity(2_048);
        s.push_str(&format!(
            "You are agent {:?} in the kage multi-agent system.\n",
            agent.handle.name
        ));
        s.push_str(&format!(
            "You are talking to a user with role {:?}.\n",
            source_role
        ));
        s.push_str(&crate::bot::startup_context::build_requester_line(
            &self.roles,
            source_role,
        ));
        s.push('\n');
        s.push_str(crate::bot::startup_context::bounded_response_rules());
        s.push_str(crate::bot::startup_context::shared_forum_visibility_rules());
        // === KAGE BUILT-IN CAPABILITIES — consult first (mirrors codex_app_server) ===
        s.push_str(
            "== KAGE BUILT-IN CAPABILITIES — CONSULT THIS FIRST ==\n\
             Before using any codex-side MCP tool that needs user \
             confirmation, check whether kage already provides the \
             capability via one of these reply markers. kage parses \
             them post-hoc — no approval round-trip required.\n\n\
             1. **Send a file to the user via TG**:\n\
                  `[KAGE_SEND_FILE: <absolute-path>]` on its own line\n\
                Write the file to your cwd first, then emit the marker. \
                Triggered by 「傳給我」/「寫一份 X」/「直接傳檔案」.\n\n\
             2. **Persist a note**:\n\
                  `[KAGE_REMEMBER: <one-line fact>]` on its own line\n\n\
             3. **Tag a user**: inline `{{mention:<role>}}` in prose.\n\n\
             If a write tool reports approval-required, fall back to \
             plain shell `cat > <path>` — don't retry via MCP elicitation.\n\n",
        );
        s.push_str(
            "Reply in the same language the user uses. Be concise. \
             Do not invent facts. If you do not know, say so.\n\n",
        );

        if let Ok(tldr) = kokoro::reader::read_layer(&agent.handle.repo_path, Depth::Tldr) {
            if !tldr.content.trim().is_empty() {
                s.push_str("== TLDR ==\n");
                s.push_str(&tldr.content);
                s.push_str("\n\n");
            }
        }
        if let Ok(summary) = kokoro::reader::read_layer(&agent.handle.repo_path, Depth::Summary) {
            if !summary.content.trim().is_empty() {
                s.push_str("== SUMMARY ==\n");
                s.push_str(&summary.content);
                s.push_str("\n\n");
            }
        }
        if let Ok(context) = kokoro::reader::read_layer(&agent.handle.repo_path, Depth::Context) {
            if !context.content.trim().is_empty() {
                s.push_str("== CONTEXT ==\n");
                s.push_str(&context.content);
                s.push_str("\n\n");
            }
        }

        // #56 mention pipeline: known-users block teaches agents to
        // wrap user references in `{{mention:role}}` so kage can
        // expand into a real TG ping link.
        let users_block = crate::bot::mention::format_known_users_block(&self.roles);
        if !users_block.is_empty() {
            s.push_str(&users_block);
        }
        // #71 sibling-agents block: teach the agent who else exists
        // + the off-topic refusal rule (skipped for supervisor).
        let is_supervisor = self
            .supervisor_agent_name
            .as_deref()
            .map(|n| n == agent.handle.name)
            .unwrap_or(false);
        let topology_block = crate::bot::agent_topology::format_agent_topology_block(
            &agent.handle.name,
            &self.sibling_agents,
            is_supervisor,
        );
        if !topology_block.is_empty() {
            s.push_str(&topology_block);
        }

        s.push_str("== USER MESSAGE ==\n");
        s.push_str(user_text);
        s
    }
}

/// Path to the user's codex config file (`~/.codex/config.toml`). Returns
/// `None` when neither `USERPROFILE` (Windows) nor `HOME` (Unix) is set —
/// indistinguishable from "no config", we fall back to the literal label.
pub(crate) fn codex_config_path() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(".codex").join("config.toml"))
}

/// Public re-export for sibling dispatchers (e.g. `codex_app_server`) that
/// need to resolve the same default model.
pub fn codex_config_path_pub() -> Option<PathBuf> {
    codex_config_path()
}

/// Read `~/.codex/config.toml` and return the root-level `model = "..."`
/// value. Stops scanning at the first `[section]` header so a `model =`
/// inside a sub-table (e.g. `[projects.X]`) is ignored. Returns None on any
/// failure — caller already handles that with a fallback label.
///
/// Manual TOML extraction (no `toml` crate dep) — this is one line in a
/// small known file, not worth the extra dependency.
pub(crate) fn read_codex_default_model(path: &Option<PathBuf>) -> Option<String> {
    let path = path.as_ref()?;
    let raw = std::fs::read_to_string(path).ok()?;
    for line in raw.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            // Stop at first section header — only root-level `model = ...`
            // tells us the global default.
            break;
        }
        let Some(rest) = line.strip_prefix("model") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim();
        // Strip surrounding quotes; codex writes "gpt-5.4" but unquoted is
        // technically valid TOML for bare identifiers.
        let model = rest
            .trim_matches(|c: char| c == '"' || c == '\'')
            .trim()
            .to_string();
        if !model.is_empty() {
            return Some(model);
        }
    }
    None
}

impl Default for CodexCliDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AgentDispatcher for CodexCliDispatcher {
    fn cli_run_for(&self, _agent: &str) -> Option<crate::bot::dispatcher::CliRun> {
        let vendor = crate::bot::vendor::Vendor::of(crate::config::DispatcherKind::Codex)?;
        // A process per turn: it is on whatever is installed.
        Some(crate::bot::dispatcher::CliRun { vendor, program: self.binary.clone(), runs_installed: Some(true) })
    }

    fn quota_vendor_for(&self, _agent: &str) -> Option<crate::bot::vendor::Vendor> {
        Some(crate::bot::vendor::Vendor::Codex)
    }

    fn model_label(&self) -> String {
        // Resolution order:
        //   1. Explicit `-m` override on the dispatcher (rare in current
        //      kage setup — usually None).
        //   2. `model = "..."` from `~/.codex/config.toml`, read at startup,
        //      so the tag matches what codex will actually call.
        //   3. Literal `codex` as a last-resort label when the config file is
        //      missing or malformed.
        // Tag examples after R22 model_label fix:
        //   `[agent#gpt-5.4/medium/3]`      ← config default, no override
        //   `[agent#gpt-5-codex/xhigh/5]`   ← override + /L5
        //   `[agent#codex/medium/3]`        ← config unreadable (last resort)
        self.model
            .as_deref()
            .or(self.config_default_model.as_deref())
            .unwrap_or("codex")
            .to_string()
    }

    fn effort_name(&self, effort: EffortLevel) -> String {
        effort_to_codex_reasoning(effort).to_string()
    }

    fn effort_token(&self, level: EffortLevel) -> Option<&'static str> {
        Some(effort_to_codex_reasoning(level))
    }

    async fn dispatch(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
    ) -> Result<AgentResponse, DispatchError> {
        // Default (no /L<n> override) uses balanced effort.
        self.dispatch_with_effort(agent, source_role, text, EffortLevel::default())
            .await
    }

    async fn dispatch_with_effort(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
    ) -> Result<AgentResponse, DispatchError> {
        let combined = self.build_combined_prompt(agent, source_role, text);

        // Use a per-call temp file for clean output capture.
        let tmp_dir = std::env::temp_dir();
        let out_path = tmp_dir.join(format!(
            "kage-codex-{}-{}.txt",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));

        let marker = codex_marker_path(&agent.handle.repo_path);
        let resume_existing = agent.persistent_session && marker.exists();

        let mut cmd = Command::new(&self.binary);
        Vendor::stamp_author(&mut cmd, DispatcherKind::Codex);
        cmd.current_dir(&agent.handle.repo_path).arg("exec");

        // codex CLI 0.118+ requires exec-level OPTIONS (-s, -o, --color, -m,
        // -c, --skip-git-repo-check, --ephemeral) to appear BEFORE the `resume`
        // subcommand; `codex exec resume` has its own (smaller) option set and
        // rejects exec-only flags placed after it with
        // `error: unexpected argument '-s' found`.

        cmd.arg("--skip-git-repo-check");

        // `--ephemeral` is the default for non-persistent agents. Persistent
        // agents must omit it so codex writes the session to disk.
        if !agent.persistent_session {
            cmd.arg("--ephemeral");
        }

        cmd.arg("-s")
            .arg(self.sandbox.as_arg())
            .arg("-o")
            .arg(&out_path)
            .arg("--color")
            .arg("never");

        if let Some(model) = &self.model {
            cmd.arg("-m").arg(model);
        }

        // Map EffortLevel → codex `model_reasoning_effort` config override.
        // Always set explicitly so per-call effort wins over the user's
        // `~/.codex/config.toml` default.
        let reasoning_value = effort_to_codex_reasoning(effort);
        cmd.arg("-c")
            .arg(format!("model_reasoning_effort={reasoning_value:?}"));

        if resume_existing {
            // Continue this agent's prior session. CWD scoping makes
            // `--last` unambiguous because each agent has its own repo_path.
            cmd.arg("resume").arg("--last");
        }

        cmd.arg(&combined);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let usage_started = std::time::Instant::now();
        let partial = crate::bot::partial_output::PartialLog::open(&agent.handle.name);
        crate::bot::turn_control::check(&agent.handle.name)?;
        let child = cmd.spawn().map_err(|e| DispatchError::Backend {
            agent: agent.handle.name.clone(),
            message: format!("spawn codex: {e}"),
        })?;

        // Timeout kills codex AND its tool subprocesses (`Vendor::timeout_stop`).
        let output = match crate::bot::proc_tree::wait_or_kill_tree(
            child,
            crate::bot::turn_control::limit_or(self.call_timeout),
            &agent.handle.name,
            partial.clone().map(crate::bot::partial_output::codex_exec_tee),
            crate::bot::vendor::Vendor::batch_activity(crate::config::DispatcherKind::Codex),
        )
        .await
        {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                let _ = std::fs::remove_file(&out_path);
                return Err(DispatchError::Backend {
                    agent: agent.handle.name.clone(),
                    message: format!("subprocess wait: {e}"),
                });
            }
            Err(()) => {
                let _ = std::fs::remove_file(&out_path);
                return Err(crate::bot::turn_control::stop_error(&agent.handle.name));
            }
        };

        // PR-G: one usage line per finished call, failed ones included (a
        // usage-limit exit still prints `tokens used`). `codex exec` only
        // prints a total.
        let exec_tokens =
            crate::usage::from_codex_exec_stderr(&String::from_utf8_lossy(&output.stderr));
        if !exec_tokens.is_empty() || output.status.success() {
            crate::usage::record(crate::usage::TurnUsage {
                agent: agent.handle.name.clone(),
                vendor: "codex",
                model: Some(self.model_label()),
                tokens: exec_tokens,
                cost_usd: None,
                secs: usage_started.elapsed().as_secs_f64(),
                trace: crate::usage::current_trace(),
                note: None,
            });
        }

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            let _ = std::fs::remove_file(&out_path);
            // Persistent agent that tried to resume but the session was gone
            // (purged, expired): drop the marker so the NEXT call starts a
            // fresh persisted session instead of looping on a dead resume.
            if resume_existing {
                let _ = std::fs::remove_file(&marker);
                warn!(
                    target: "kage::dispatch",
                    agent = %agent.handle.name,
                    "codex resume --last failed; cleared marker so next call starts fresh"
                );
            }
            return Err(DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: format!(
                    "codex exited with {}: {}",
                    output.status.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
                    stderr.trim()
                ),
            });
        }

        // First successful persistent call: write the marker so subsequent
        // dispatches use `resume --last`. Best-effort; failure to write is
        // logged but does not fail the reply (the agent just gets a fresh
        // persisted session next turn — annoying but safe).
        if agent.persistent_session && !resume_existing {
            if let Err(e) = std::fs::write(&marker, b"") {
                warn!(
                    target: "kage::dispatch",
                    agent = %agent.handle.name,
                    error = %e,
                    "codex persistent session marker write failed; next turn will start fresh"
                );
            }
        }

        // Read the -o output file (clean reply, no progress noise).
        let reply = match std::fs::read_to_string(&out_path) {
            Ok(s) => {
                let _ = std::fs::remove_file(&out_path);
                s.trim().to_string()
            }
            Err(_) => {
                // Fall back to stdout if -o file missing for some reason.
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            }
        };

        if reply.is_empty() {
            return Err(DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: "codex returned empty response".into(),
            });
        }

        // Codex doesn't expose model name per call in its JSON event stream,
        // so fall back to model_label() (which resolves via -m override →
        // ~/.codex/config.toml → "codex"). This still produces an accurate
        // tag because codex_label() reads the same config the codex binary
        // is using.
        if let Some(p) = &partial {
            p.finish_ok();
        }
        Ok(AgentResponse {
            text: reply,
            actual_model: Some(self.model_label()),
        })
    }


}

#[cfg(test)]
mod tests {
    use super::*;

    /// PR-G 呼叫點：失敗的呼叫（例如額度用完）stderr 也有 tokens used，
    /// 要在檢查離開碼之前記。
    #[test]
    fn usage_is_recorded_before_the_exit_code_check() {
        let src = include_str!("codex_cli_dispatcher.rs");
        let code = src.split(&["#[cfg(", "test)]"].concat()).next().unwrap();
        let rec = code.find(&["crate::usage::", "record("].concat()).expect("沒有寫用量");
        let exit_check = code.find(&["if !output.status.", "success()"].concat()).expect("離開碼檢查不見了");
        assert!(rec < exit_check, "要在檢查離開碼之前記用量，否則失敗回合漏記");
    }
    use crate::agents::AgentHandle;
    use crate::config::BoundarySpec;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn defaults_sensible() {
        let d = CodexCliDispatcher::new();
        assert_eq!(d.binary, PathBuf::from("codex"));
        assert!(d.model.is_none());
        assert_eq!(d.call_timeout, Vendor::turn_limit(DispatcherKind::Codex));
        assert_eq!(d.sandbox, SandboxMode::ReadOnly);
    }

    #[test]
    fn effort_maps_to_codex_reasoning_tier() {
        assert_eq!(effort_to_codex_reasoning(EffortLevel::L1), "minimal");
        assert_eq!(effort_to_codex_reasoning(EffortLevel::L2), "low");
        assert_eq!(effort_to_codex_reasoning(EffortLevel::L3), "medium");
        assert_eq!(effort_to_codex_reasoning(EffortLevel::L4), "high");
        assert_eq!(effort_to_codex_reasoning(EffortLevel::L5), "xhigh");
    }

    #[test]
    fn read_codex_model_root_level() {
        let dir = TempDir::new().unwrap();
        let cfg = dir.path().join("config.toml");
        fs::write(
            &cfg,
            "model = \"gpt-5.4\"\nmodel_reasoning_effort = \"xhigh\"\n",
        )
        .unwrap();
        assert_eq!(
            read_codex_default_model(&Some(cfg)),
            Some("gpt-5.4".to_string())
        );
    }

    #[test]
    fn read_codex_model_stops_at_section() {
        let dir = TempDir::new().unwrap();
        let cfg = dir.path().join("config.toml");
        // A `model = ...` inside [projects.X] must NOT win over the root.
        fs::write(
            &cfg,
            "model = \"gpt-5\"\n[projects.foo]\nmodel = \"something-else\"\n",
        )
        .unwrap();
        assert_eq!(
            read_codex_default_model(&Some(cfg)),
            Some("gpt-5".to_string())
        );
    }

    #[test]
    fn read_codex_model_only_inside_section_returns_none() {
        let dir = TempDir::new().unwrap();
        let cfg = dir.path().join("config.toml");
        fs::write(
            &cfg,
            "[projects.foo]\nmodel = \"only-in-section\"\n",
        )
        .unwrap();
        assert_eq!(read_codex_default_model(&Some(cfg)), None);
    }

    #[test]
    fn read_codex_model_missing_file_is_none() {
        let dir = TempDir::new().unwrap();
        let cfg = dir.path().join("does-not-exist.toml");
        assert_eq!(read_codex_default_model(&Some(cfg)), None);
    }

    #[test]
    fn read_codex_model_handles_unquoted_value() {
        // TOML permits unquoted bare identifiers; codex always writes
        // quoted, but be liberal in what we accept.
        let dir = TempDir::new().unwrap();
        let cfg = dir.path().join("config.toml");
        fs::write(&cfg, "model = gpt-5-codex\n").unwrap();
        assert_eq!(
            read_codex_default_model(&Some(cfg)),
            Some("gpt-5-codex".to_string())
        );
    }

    #[test]
    fn model_label_uses_config_default_when_no_override() {
        // Manually construct a dispatcher with a known config_default_model
        // and assert model_label resolves to it (instead of "codex").
        let d = CodexCliDispatcher {
            binary: PathBuf::from("codex"),
            model: None,
            call_timeout: Vendor::turn_limit(DispatcherKind::Codex),
            sandbox: SandboxMode::ReadOnly,
            config_default_model: Some("gpt-5.4".to_string()),
            roles: std::collections::HashMap::new(),
            sibling_agents: std::sync::Arc::new(Vec::new()),
            supervisor_agent_name: None,
        };
        assert_eq!(d.model_label(), "gpt-5.4");
    }

    #[test]
    fn model_label_uses_explicit_override_when_set() {
        // `-m gpt-5-codex` wins over config default.
        let d = CodexCliDispatcher {
            binary: PathBuf::from("codex"),
            model: Some("gpt-5-codex".to_string()),
            call_timeout: Vendor::turn_limit(DispatcherKind::Codex),
            sandbox: SandboxMode::ReadOnly,
            config_default_model: Some("gpt-5.4".to_string()),
            roles: std::collections::HashMap::new(),
            sibling_agents: std::sync::Arc::new(Vec::new()),
            supervisor_agent_name: None,
        };
        assert_eq!(d.model_label(), "gpt-5-codex");
    }

    #[test]
    fn model_label_falls_back_to_codex_when_nothing_resolves() {
        let d = CodexCliDispatcher {
            binary: PathBuf::from("codex"),
            model: None,
            call_timeout: Vendor::turn_limit(DispatcherKind::Codex),
            sandbox: SandboxMode::ReadOnly,
            config_default_model: None,
            roles: std::collections::HashMap::new(),
            sibling_agents: std::sync::Arc::new(Vec::new()),
            supervisor_agent_name: None,
        };
        assert_eq!(d.model_label(), "codex");
    }

    #[test]
    fn builders_chain() {
        let d = CodexCliDispatcher::new()
            .with_binary("/usr/local/bin/codex")
            .with_model("gpt-5-codex")
            .with_timeout(Duration::from_secs(60))
            .with_sandbox(SandboxMode::WorkspaceWrite);
        assert_eq!(d.model.as_deref(), Some("gpt-5-codex"));
        assert_eq!(d.sandbox, SandboxMode::WorkspaceWrite);
    }

    #[test]
    fn sandbox_mode_arg_strings() {
        assert_eq!(SandboxMode::ReadOnly.as_arg(), "read-only");
        assert_eq!(SandboxMode::WorkspaceWrite.as_arg(), "workspace-write");
        assert_eq!(SandboxMode::DangerFullAccess.as_arg(), "danger-full-access");
    }

    #[test]
    fn marker_path_is_inside_repo() {
        let repo = PathBuf::from("/tmp/agent-x");
        let m = codex_marker_path(&repo);
        assert!(m.starts_with(&repo));
        assert_eq!(m.file_name().unwrap(), CODEX_SESSION_MARKER);
    }

    #[test]
    fn marker_round_trip_via_filesystem() {
        // Sanity: write a marker, see it exists, remove it, see it doesn't.
        // Mirrors what dispatch() does after a successful persistent first call.
        let dir = TempDir::new().unwrap();
        let m = codex_marker_path(dir.path());
        assert!(!m.exists());
        std::fs::write(&m, b"").unwrap();
        assert!(m.exists());
        std::fs::remove_file(&m).unwrap();
        assert!(!m.exists());
    }

    #[test]
    fn combined_prompt_layout() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("TLDR.md"), "tldr line").unwrap();
        fs::write(dir.path().join("SUMMARY.md"), "summary line").unwrap();
        let agent = LoadedAgent {
            handle: AgentHandle {
                name: "supervisor".into(),
                repo_path: dir.path().to_path_buf(),
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        };
        let d = CodexCliDispatcher::new();
        let p = d.build_combined_prompt(&agent, "owner", "hello there");
        assert!(p.contains("agent \"supervisor\""));
        assert!(p.contains("role \"owner\""));
        assert!(p.contains("tldr line"));
        assert!(p.contains("summary line"));
        assert!(p.contains("== USER MESSAGE =="));
        assert!(p.contains("hello there"));
    }
}
