//! Gemini CLI reviewer — semantic 2nd pass via Owner's Google OAuth.
//! Same contract as [`super::llm::CodexLlmReviewer`]: review a proposed
//! reply, return Pass / Flag / Block.
//!
//! `gemini-cli` is pure Node.js, so we spawn `node bundle/gemini.js
//! --prompt …` directly to bypass the `.cmd` wrapper that Rust 1.77+
//! refuses to feed special-character arguments to (BatBadBut mitigation).
//! Reply goes to stdout — no `-o` temp file mechanic exists.
//!
//! Reuses [`super::llm::build_prompt`] and [`super::llm::parse_finding`] —
//! the prompt and verdict format are identical to the codex reviewer, so
//! duplicating them would only add maintenance burden.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;
use tokio::time::timeout;

use crate::agents::LoadedAgent;
use crate::reviewer::llm::{build_prompt_with_rules, parse_finding_with_segments, LlmFinding, LlmReviewer};
use crate::reviewer::ReviewerError;

/// Default subprocess timeout. Reviewer turns are short; first call after
/// process boot may cold-start in 5-10 s.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// Gemini-backed reviewer. Same contract as [`super::llm::CodexLlmReviewer`].
pub struct GeminiLlmReviewer {
    /// Path to `node.exe` (or `"node"` on PATH).
    pub node_bin: PathBuf,
    /// Path to `bundle/gemini.js`.
    pub script: PathBuf,
    /// Optional model override (e.g. `gemini-2.5-flash`).
    pub model: Option<String>,
    /// Per-call timeout.
    pub call_timeout: Duration,
}

impl GeminiLlmReviewer {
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
            call_timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Override node binary path.
    pub fn with_node_bin(mut self, p: impl Into<PathBuf>) -> Self {
        self.node_bin = p.into();
        self
    }

    /// Override gemini.js script path.
    pub fn with_script(mut self, p: impl Into<PathBuf>) -> Self {
        self.script = p.into();
        self
    }

    /// Override model.
    pub fn with_model(mut self, m: impl Into<String>) -> Self {
        self.model = Some(m.into());
        self
    }

    /// Override timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.call_timeout = t;
        self
    }
}

impl Default for GeminiLlmReviewer {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl LlmReviewer for GeminiLlmReviewer {
    async fn review(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        user_text: &str,
        reply_text: &str,
        sibling_agents: &[LoadedAgent],
        supervisor_agent_name: Option<&str>,
        segments: &[String],
    ) -> Result<LlmFinding, ReviewerError> {
        let prompt = build_prompt_with_rules(
            agent,
            source_role,
            user_text,
            reply_text,
            sibling_agents,
            supervisor_agent_name,
            None,
            segments,
        );

        let mut cmd = Command::new(&self.node_bin);
        cmd.arg(&self.script);
        if let Some(model) = &self.model {
            cmd.arg("--model").arg(model);
        }
        cmd.arg("--prompt").arg(&prompt);

        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = cmd
            .spawn()
            .map_err(|e| ReviewerError::Io(std::io::Error::other(format!("spawn gemini: {e}"))))?;

        let output = match timeout(self.call_timeout, child.wait_with_output()).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                return Err(ReviewerError::Io(std::io::Error::other(format!(
                    "gemini wait: {e}"
                ))));
            }
            Err(_) => {
                return Err(ReviewerError::Io(std::io::Error::other(
                    "gemini review timed out",
                )));
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            return Err(ReviewerError::Io(std::io::Error::other(format!(
                "gemini exited {}: {}",
                output
                    .status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".into()),
                stderr.trim()
            ))));
        }

        let body = String::from_utf8_lossy(&output.stdout).into_owned();
        Ok(parse_finding_with_segments(&body, segments.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_sensible() {
        let r = GeminiLlmReviewer::new();
        assert_eq!(r.node_bin, PathBuf::from("node"));
        assert!(r.model.is_none());
        assert_eq!(r.call_timeout, DEFAULT_TIMEOUT);
        assert!(r.script.ends_with("gemini.js"));
    }

    #[test]
    fn builders_chain() {
        let r = GeminiLlmReviewer::new()
            .with_node_bin("/usr/bin/node")
            .with_script("/opt/gemini/bundle/gemini.js")
            .with_model("gemini-2.5-flash")
            .with_timeout(Duration::from_secs(45));
        assert_eq!(r.node_bin, PathBuf::from("/usr/bin/node"));
        assert_eq!(r.script, PathBuf::from("/opt/gemini/bundle/gemini.js"));
        assert_eq!(r.model.as_deref(), Some("gemini-2.5-flash"));
        assert_eq!(r.call_timeout, Duration::from_secs(45));
    }
}
