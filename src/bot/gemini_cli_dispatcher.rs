
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;
use tokio::time::timeout;
use tracing::warn;

use crate::bot::vendor::Vendor;
use crate::config::DispatcherKind;
use crate::agents::LoadedAgent;
use crate::bot::dispatcher::{AgentDispatcher, AgentResponse, DispatchError};
use crate::kokoro::{self, Depth};

/// Real LLM dispatcher backed by the local `gemini` CLI (Google OAuth).
pub struct GeminiCliDispatcher {
    /// Path to `node.exe` (or just `"node"` if on PATH).
    pub node_bin: PathBuf,
    /// Path to `bundle/gemini.js` inside the npm package.
    pub script: PathBuf,
    /// Optional model override (e.g. `gemini-2.5-flash`, `gemini-2.5-pro`).
    pub model: Option<String>,
    /// Per-call timeout. Default [`Vendor::turn_limit`].
    pub call_timeout: Duration,
    /// Role key → spec, for the shared per-turn requester line (display
    /// names). Empty until [`Self::with_roles`]; the line still names the raw
    /// role, and that person's answering note still rides under it.
    pub roles: std::collections::HashMap<String, crate::config::RoleSpec>,
}

impl GeminiCliDispatcher {
    /// Build with sensible defaults — `node` from PATH, script auto-located
    /// at `%APPDATA%\npm\node_modules\@google\gemini-cli\bundle\gemini.js`,
    /// no model override, 60 s timeout.
    pub fn new() -> Self {
        let default_script = std::env::var("APPDATA")
            .ok()
            .map(PathBuf::from)
            .map(|p| {
                p.join("npm")
                    .join("node_modules")
                    .join("@google")
                    .join("gemini-cli")
                    .join("bundle")
                    .join("gemini.js")
            })
            .unwrap_or_else(|| PathBuf::from("gemini.js"));

        Self {
            node_bin: PathBuf::from("node"),
            script: default_script,
            model: None,
            call_timeout: Vendor::turn_limit(DispatcherKind::Gemini),
            roles: std::collections::HashMap::new(),
        }
    }

    /// Override the node binary path.
    pub fn with_node_bin(mut self, p: impl Into<PathBuf>) -> Self {
        self.node_bin = p.into();
        self
    }

    /// Override the gemini.js script path.
    pub fn with_script(mut self, p: impl Into<PathBuf>) -> Self {
        self.script = p.into();
        self
    }

    /// Override the model.
    pub fn with_model(mut self, m: impl Into<String>) -> Self {
        self.model = Some(m.into());
        self
    }

    /// Roles for the shared per-turn requester line — the same map every
    /// other dispatcher is given.
    pub fn with_roles(
        mut self,
        roles: std::collections::HashMap<String, crate::config::RoleSpec>,
    ) -> Self {
        self.roles = roles;
        self
    }

    /// Override the timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.call_timeout = t;
        self
    }

    /// Build the combined prompt (system context + user message). Like codex,
    /// gemini-cli's one-shot mode has no separate `--system-prompt` flag, so
    /// we prepend the agent context directly.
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
        s.push_str(
            "Reply in the same language the user uses. Be concise. \
             Do not invent facts. If you do not know, say so.\n\n",
        );
        s.push_str(&crate::bot::startup_context::build_requester_line(
            &self.roles,
            source_role,
        ));
        s.push_str("\n\n");
        // This prompt does not carry kage's shared rules, so the one rule the
        // note depends on — how to record feedback — is added by hand.
        s.push_str(&crate::bot::person_notes::capability_instructions());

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

        s.push_str("== USER MESSAGE ==\n");
        s.push_str(user_text);
        s
    }
}

impl Default for GeminiCliDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AgentDispatcher for GeminiCliDispatcher {
    fn cli_run_for(&self, _agent: &str) -> Option<crate::bot::dispatcher::CliRun> {
        let vendor = crate::bot::vendor::Vendor::of(crate::config::DispatcherKind::Gemini)?;
        // Named so the vendor is known; its version is not tracked (see
        // `Vendor::version_source`).
        Some(crate::bot::dispatcher::CliRun { vendor, program: self.node_bin.clone(), runs_installed: None })
    }

    fn model_label(&self) -> String {
        self.model.as_deref().unwrap_or("gemini").to_string()
    }

    async fn dispatch(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
    ) -> Result<AgentResponse, DispatchError> {
        let combined = self.build_combined_prompt(agent, source_role, text);

        // Spawn `node bundle/gemini.js --prompt <combined> [--model <m>]`.
        // We invoke node directly to skip the .cmd wrapper that Rust 1.77+
        // refuses to feed special-character arguments to.
        let mut cmd = Command::new(&self.node_bin);
        Vendor::stamp_author(&mut cmd, DispatcherKind::Gemini);
        cmd.arg(&self.script);

        if let Some(model) = &self.model {
            cmd.arg("--model").arg(model);
        }

        // `--prompt` (with the long form) runs a one-shot completion and
        // exits with the reply on stdout, no REPL.
        cmd.arg("--prompt").arg(&combined);

        // R22: switch to JSON output so we can parse the actual model
        // (gemini multi-model setup — utility-router + main gen) and
        // surface the real generator in the reply tag.
        cmd.arg("--output-format").arg("json");

        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let partial = crate::bot::partial_output::PartialLog::open(&agent.handle.name);
        crate::bot::turn_control::check(&agent.handle.name)?;
        let child = cmd.spawn().map_err(|e| DispatchError::Backend {
            agent: agent.handle.name.clone(),
            message: format!("spawn gemini: {e}"),
        })?;

        let usage_started = std::time::Instant::now();
        // Timeout kills gemini AND its tool subprocesses (`Vendor::timeout_stop`).
        let output = match crate::bot::proc_tree::wait_or_kill_tree(
            child,
            crate::bot::turn_control::limit_or(self.call_timeout),
            &agent.handle.name,
            partial.clone().map(crate::bot::partial_output::raw_tee),
            crate::bot::vendor::Vendor::batch_activity(crate::config::DispatcherKind::Gemini),
        )
        .await
        {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                return Err(DispatchError::Backend {
                    agent: agent.handle.name.clone(),
                    message: format!("subprocess wait: {e}"),
                });
            }
            Err(()) => return Err(crate::bot::turn_control::stop_error(&agent.handle.name)),
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            return Err(DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: format!(
                    "gemini exited with {}: {}",
                    output
                        .status
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "?".into()),
                    stderr.trim()
                ),
            });
        }

        let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if raw.is_empty() {
            return Err(DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: "gemini returned empty response".into(),
            });
        }

        // R22: parse gemini's `--output-format json` envelope. Observed shape:
        //   { "response": "...", "stats": {"models": {"gemini-3.1-flash-lite": {...}, "gemini-3-flash-preview": {...}}}, ... }
        // Gemini may invoke several models per call (utility router → main
        // gen). The main generator is typically the *last* key in
        // stats.models, so prefer that for the actual_model field.
        let parsed: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                warn!(target: "kage::dispatch", agent = %agent.handle.name, error = %e, "gemini json parse failed; treating stdout as plain text");
                if let Some(p) = &partial {
                    p.finish_ok();
                }
                return Ok(AgentResponse {
                    text: raw,
                    actual_model: None,
                });
            }
        };

        let reply = parsed
            .get("response")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if reply.is_empty() {
            return Err(DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: "gemini returned empty `response` field".into(),
            });
        }
        let actual_model = parsed
            .get("stats")
            .and_then(|s| s.get("models"))
            .and_then(|m| m.as_object())
            .and_then(|m| m.keys().last().cloned());

        // PR-G: one usage line per turn.
        crate::usage::record(crate::usage::TurnUsage {
            agent: agent.handle.name.clone(),
            vendor: "gemini",
            model: actual_model.clone(),
            tokens: parsed
                .get("stats")
                .map(crate::usage::from_gemini_stats)
                .unwrap_or_default(),
            cost_usd: None,
            secs: usage_started.elapsed().as_secs_f64(),
            trace: crate::usage::current_trace(),
            note: None,
        });

        if let Some(p) = &partial {
            p.finish_ok();
        }
        Ok(AgentResponse {
            text: reply,
            actual_model,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::config::BoundarySpec;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn defaults_sensible() {
        let d = GeminiCliDispatcher::new();
        assert_eq!(d.node_bin, PathBuf::from("node"));
        assert!(d.model.is_none());
        assert_eq!(d.call_timeout, Vendor::turn_limit(DispatcherKind::Gemini));
        // Script defaults to the npm-global path when APPDATA is present.
        assert!(d.script.ends_with("gemini.js"));
    }

    #[test]
    fn builders_chain() {
        let d = GeminiCliDispatcher::new()
            .with_node_bin("/usr/bin/node")
            .with_script("/opt/gemini/bundle/gemini.js")
            .with_model("gemini-2.5-flash")
            .with_timeout(Duration::from_secs(30));
        assert_eq!(d.node_bin, PathBuf::from("/usr/bin/node"));
        assert_eq!(d.script, PathBuf::from("/opt/gemini/bundle/gemini.js"));
        assert_eq!(d.model.as_deref(), Some("gemini-2.5-flash"));
        assert_eq!(d.call_timeout, Duration::from_secs(30));
    }

    #[test]
    fn model_label_format() {
        let d = GeminiCliDispatcher::new();
        assert_eq!(d.model_label(), "gemini");
        let d2 = d.with_model("gemini-2.5-flash");
        assert_eq!(d2.model_label(), "gemini-2.5-flash");
    }

    #[test]
    fn combined_prompt_layout() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("TLDR.md"), "tldr line").unwrap();
        fs::write(dir.path().join("SUMMARY.md"), "summary line").unwrap();
        let agent = LoadedAgent {
            handle: AgentHandle {
                name: "router".into(),
                repo_path: dir.path().to_path_buf(),
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        };
        let d = GeminiCliDispatcher::new();
        let p = d.build_combined_prompt(&agent, "owner", "hello there");
        assert!(p.contains("agent \"router\""));
        assert!(p.contains("role \"owner\""));
        assert!(p.contains("tldr line"));
        assert!(p.contains("summary line"));
        assert!(p.contains("== USER MESSAGE =="));
        // Shared per-turn requester line + the rule for recording feedback.
        assert!(p.contains(crate::bot::startup_context::REQUESTER_MARKER), "{p}");
        assert!(p.contains(crate::bot::person_notes::MARKER_PREFIX), "{p}");
        let user = p.find("== USER MESSAGE ==").unwrap();
        assert!(p.find(crate::bot::startup_context::REQUESTER_MARKER).unwrap() < user);
        assert!(p.contains("hello there"));
    }
    #[test]
    fn the_requester_line_names_the_speaker_once_roles_are_given() {
        let dir = tempfile::tempdir().unwrap();
        let agent = LoadedAgent {
            handle: AgentHandle { name: "家庭".into(), repo_path: dir.path().to_path_buf() },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        };
        let mut roles = std::collections::HashMap::new();
        roles.insert(
            "red".to_string(),
            crate::config::RoleSpec { display_name: Some("小青".to_string()), ..Default::default() },
        );
        let p = GeminiCliDispatcher::new().with_roles(roles).build_combined_prompt(&agent, "red", "hi");
        assert!(p.contains("【本回合提問者：小青（red）"), "{p}");
    }

    /// Both places the daemon builds this dispatcher hand it the roles, like
    /// every other dispatcher's construction does.
    #[test]
    fn the_daemon_gives_this_dispatcher_the_roles() {
        let main_rs = include_str!("../main.rs");
        let code: String = main_rs
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let built = ["GeminiCliDispatcher::", "new()"].concat();
        let wired = [built.as_str(), ".with_roles(roles.clone())"].concat();
        assert_eq!(code.matches(&built).count(), 2, "construction sites moved — update this guard");
        assert_eq!(code.matches(&wired).count(), 2, "a GeminiCliDispatcher is built without the roles");
    }
}
