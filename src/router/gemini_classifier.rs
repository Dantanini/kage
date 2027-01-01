//! Gemini CLI classifier — uses Owner's Google OAuth instead of an API key.
//! Same contract as [`super::CodexClassifier`]: pick one agent + confidence
//! from a candidate list.
//!
//! `gemini-cli` is pure Node.js, so we spawn `node bundle/gemini.js
//! --prompt …` directly to bypass the `.cmd` wrapper that Rust 1.77+
//! refuses to feed special-character arguments to (BatBadBut mitigation).
//! Reply goes to stdout — no `-o` temp file mechanic exists in gemini-cli's
//! one-shot mode.
//!
//! Reuses [`super::codex_classifier::parse_classification`] for the line
//! parser — the response shape (`AGENT:` / `CONFIDENCE:`) is identical, so
//! there is no point duplicating the parser or its eight tolerance tests.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;
use tokio::time::timeout;

use super::classifier::{Classification, Classifier, ClassifierError};
use super::codex_classifier::parse_classification;

/// Default subprocess timeout. Gemini-2.5-flash is the typical model and
/// answers ~1 s for short prompts; first call after process boot is the
/// outlier (up to 10 s cold start).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Classifier backed by the local `gemini` CLI.
pub struct GeminiClassifier {
    /// Path to `node.exe` (or `"node"` on PATH).
    pub node_bin: PathBuf,
    /// Path to `bundle/gemini.js`.
    pub script: PathBuf,
    /// Optional model override (e.g. `gemini-2.5-flash`).
    pub model: Option<String>,
    /// Per-call timeout.
    pub call_timeout: Duration,
}

impl GeminiClassifier {
    /// Build with sensible defaults — `node` from PATH, script auto-located
    /// at `%APPDATA%\npm\node_modules\@google\gemini-cli\bundle\gemini.js`,
    /// no model override, 30 s timeout.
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

    /// Override the timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.call_timeout = t;
        self
    }
}

impl Default for GeminiClassifier {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Classifier for GeminiClassifier {
    async fn classify(
        &self,
        text: &str,
        candidates: &[&str],
    ) -> Result<Classification, ClassifierError> {
        let prompt = super::codex_classifier::CodexClassifier::build_prompt(text, candidates);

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
            .map_err(|e| ClassifierError::Api(format!("spawn gemini: {e}")))?;

        let output = match timeout(self.call_timeout, child.wait_with_output()).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => return Err(ClassifierError::Api(format!("gemini wait: {e}"))),
            Err(_) => return Err(ClassifierError::Api("gemini classifier timeout".into())),
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            return Err(ClassifierError::Api(format!(
                "gemini exited {}: {}",
                output
                    .status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".into()),
                stderr.trim()
            )));
        }

        let raw = String::from_utf8_lossy(&output.stdout).into_owned();
        parse_classification(&raw, candidates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_sensible() {
        let c = GeminiClassifier::new();
        assert_eq!(c.node_bin, PathBuf::from("node"));
        assert!(c.model.is_none());
        assert_eq!(c.call_timeout, DEFAULT_TIMEOUT);
        assert!(c.script.ends_with("gemini.js"));
    }

    #[test]
    fn builders_chain() {
        let c = GeminiClassifier::new()
            .with_node_bin("/usr/bin/node")
            .with_script("/opt/gemini/bundle/gemini.js")
            .with_model("gemini-2.5-flash")
            .with_timeout(Duration::from_secs(20));
        assert_eq!(c.node_bin, PathBuf::from("/usr/bin/node"));
        assert_eq!(c.script, PathBuf::from("/opt/gemini/bundle/gemini.js"));
        assert_eq!(c.model.as_deref(), Some("gemini-2.5-flash"));
        assert_eq!(c.call_timeout, Duration::from_secs(20));
    }
}
