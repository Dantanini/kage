//! Codex CLI classifier — uses Owner's ChatGPT subscription instead of an
//! OpenAI API key. Plays the same role as `OpenAiClassifier`: take a
//! free-form message + candidate agent list, return `(agent, confidence)`.
//!
//! Spawns `codex exec --skip-git-repo-check --ephemeral [-m MODEL] -o FILE
//! "<prompt>"` per call. The prompt asks codex to reply with two
//! marker-prefixed lines:
//!
//! ```text
//! AGENT: <name>
//! CONFIDENCE: <0.0-1.0>
//! ```
//!
//! `parse_classification` is whitespace/case tolerant and rejects any
//! agent not in the candidate list (defence against the LLM hallucinating
//! a target). On any subprocess / parse failure, the router treats the
//! classifier as absent and falls back to the configured fallback agent —
//! same behaviour as missing API keys.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;
use tokio::time::timeout;

use super::classifier::{Classification, Classifier, ClassifierError};

/// Default subprocess timeout. Classification turns are short — gpt-5-mini
/// usually answers in <5s — but codex first-run can be slow.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Classifier backed by the local `codex` CLI.
pub struct CodexClassifier {
    /// Path to the `codex` binary (or `"codex"` if on PATH).
    pub binary: PathBuf,
    /// Optional model override (e.g. `gpt-5-mini`).
    pub model: Option<String>,
    /// Per-call timeout.
    pub call_timeout: Duration,
}

impl CodexClassifier {
    /// Build with sensible defaults — `codex` from PATH, no model override,
    /// 30s timeout.
    pub fn new() -> Self {
        Self {
            binary: PathBuf::from("codex"),
            model: None,
            call_timeout: DEFAULT_TIMEOUT,
        }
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

    /// Build the prompt body shown to codex.
    pub(crate) fn build_prompt(text: &str, candidates: &[&str]) -> String {
        let mut s = String::with_capacity(512);
        s.push_str(
            "You are a routing classifier for a multi-agent system. Pick the \
             single most likely agent for the user message and reply with \
             EXACTLY this format (two lines, no prose, no fences):\n\
             AGENT: <name>\n\
             CONFIDENCE: <0.0-1.0>\n\n\
             Rules:\n\
             - <name> MUST be one of the candidate agents listed below.\n\
             - <0.0-1.0> reflects how sure you are. Use 0.5 if unsure.\n\
             - If the message obviously does not fit any candidate, pick the \
               closest one with low confidence.\n\n\
             == CANDIDATE AGENTS ==\n",
        );
        for c in candidates {
            s.push_str("- ");
            s.push_str(c);
            s.push('\n');
        }
        s.push_str("\n== USER MESSAGE ==\n");
        s.push_str(text);
        s
    }
}

impl Default for CodexClassifier {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Classifier for CodexClassifier {
    async fn classify(
        &self,
        text: &str,
        candidates: &[&str],
    ) -> Result<Classification, ClassifierError> {
        let prompt = Self::build_prompt(text, candidates);

        let tmp_dir = std::env::temp_dir();
        let out_path = tmp_dir.join(format!(
            "kage-classify-{}-{}.txt",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));

        let mut cmd = Command::new(&self.binary);
        cmd.arg("exec")
            .arg("--skip-git-repo-check")
            .arg("--ephemeral")
            .arg("-o")
            .arg(&out_path)
            .arg("--color")
            .arg("never");

        if let Some(model) = &self.model {
            cmd.arg("-m").arg(model);
        }

        cmd.arg(&prompt);
        cmd.kill_on_drop(true).stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = cmd
            .spawn()
            .map_err(|e| ClassifierError::Api(format!("spawn codex: {e}")))?;

        let output = match timeout(self.call_timeout, child.wait_with_output()).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                let _ = std::fs::remove_file(&out_path);
                return Err(ClassifierError::Api(format!("codex wait: {e}")));
            }
            Err(_) => {
                let _ = std::fs::remove_file(&out_path);
                return Err(ClassifierError::Api("codex classifier timeout".into()));
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            let _ = std::fs::remove_file(&out_path);
            return Err(ClassifierError::Api(format!(
                "codex exited {}: {}",
                output
                    .status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".into()),
                stderr.trim()
            )));
        }

        let raw = match std::fs::read_to_string(&out_path) {
            Ok(s) => {
                let _ = std::fs::remove_file(&out_path);
                s
            }
            Err(_) => String::from_utf8_lossy(&output.stdout).into_owned(),
        };

        parse_classification(&raw, candidates)
    }
}

/// Parse codex's two-line output into `Classification`. Tolerant of leading
/// whitespace, surrounding ``` fences, and surrounding chatter — extracts
/// the first valid `AGENT:`/`CONFIDENCE:` pair.
pub(crate) fn parse_classification(
    raw: &str,
    candidates: &[&str],
) -> Result<Classification, ClassifierError> {
    let mut agent: Option<String> = None;
    let mut confidence: Option<f32> = None;

    for line in raw.lines() {
        let line = line.trim().trim_start_matches('`').trim();
        let upper_prefix_match = line
            .split_once(':')
            .map(|(prefix, value)| (prefix.trim().to_ascii_uppercase(), value.trim().to_string()));

        if let Some((prefix, value)) = upper_prefix_match {
            match prefix.as_str() {
                "AGENT" if agent.is_none() => agent = Some(value),
                "CONFIDENCE" if confidence.is_none() => {
                    confidence = value.parse::<f32>().ok();
                }
                _ => {}
            }
        }

        if agent.is_some() && confidence.is_some() {
            break;
        }
    }

    let agent = agent.ok_or_else(|| {
        ClassifierError::Parse(format!("no AGENT: line in codex output: {raw:?}"))
    })?;
    let confidence = confidence.unwrap_or(0.5).clamp(0.0, 1.0);

    if !candidates.iter().any(|c| **c == agent) {
        return Err(ClassifierError::UnknownAgent(agent));
    }

    Ok(Classification { agent, confidence })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_sensible() {
        let c = CodexClassifier::new();
        assert_eq!(c.binary, PathBuf::from("codex"));
        assert!(c.model.is_none());
        assert_eq!(c.call_timeout, DEFAULT_TIMEOUT);
    }

    #[test]
    fn builders_chain() {
        let c = CodexClassifier::new()
            .with_binary("/usr/local/bin/codex")
            .with_model("gpt-5-mini")
            .with_timeout(Duration::from_secs(15));
        assert_eq!(c.binary, PathBuf::from("/usr/local/bin/codex"));
        assert_eq!(c.model.as_deref(), Some("gpt-5-mini"));
        assert_eq!(c.call_timeout, Duration::from_secs(15));
    }

    #[test]
    fn prompt_lists_candidates_and_message() {
        let p = CodexClassifier::build_prompt("demo1 投資值得嗎", &["finance", "baby"]);
        assert!(p.contains("AGENT: <name>"));
        assert!(p.contains("CONFIDENCE: <0.0-1.0>"));
        assert!(p.contains("- finance"));
        assert!(p.contains("- baby"));
        assert!(p.contains("demo1 投資值得嗎"));
    }

    #[test]
    fn parse_clean_output() {
        let raw = "AGENT: finance\nCONFIDENCE: 0.9\n";
        let r = parse_classification(raw, &["finance", "baby"]).unwrap();
        assert_eq!(r.agent, "finance");
        assert!((r.confidence - 0.9).abs() < 0.001);
    }

    #[test]
    fn parse_tolerates_surrounding_chatter() {
        let raw = "Sure, I picked the agent for you:\n\
                   AGENT: baby\n\
                   CONFIDENCE: 0.7\n\
                   Hope that helps!";
        let r = parse_classification(raw, &["finance", "baby"]).unwrap();
        assert_eq!(r.agent, "baby");
    }

    #[test]
    fn parse_tolerates_lower_case_prefix() {
        let raw = "agent: finance\nconfidence: 0.8";
        let r = parse_classification(raw, &["finance"]).unwrap();
        assert_eq!(r.agent, "finance");
    }

    #[test]
    fn parse_tolerates_code_fences() {
        let raw = "```\nAGENT: baby\nCONFIDENCE: 0.6\n```";
        let r = parse_classification(raw, &["baby"]).unwrap();
        assert_eq!(r.agent, "baby");
    }

    #[test]
    fn parse_defaults_confidence_when_missing() {
        let raw = "AGENT: finance";
        let r = parse_classification(raw, &["finance"]).unwrap();
        assert_eq!(r.confidence, 0.5);
    }

    #[test]
    fn parse_clamps_out_of_range_confidence() {
        let r = parse_classification("AGENT: finance\nCONFIDENCE: 9.9", &["finance"]).unwrap();
        assert_eq!(r.confidence, 1.0);
        let r = parse_classification("AGENT: finance\nCONFIDENCE: -2", &["finance"]).unwrap();
        assert_eq!(r.confidence, 0.0);
    }

    #[test]
    fn parse_rejects_unknown_agent() {
        let raw = "AGENT: ghost\nCONFIDENCE: 0.9";
        let err = parse_classification(raw, &["finance", "baby"]).unwrap_err();
        assert!(matches!(err, ClassifierError::UnknownAgent(_)));
    }

    #[test]
    fn parse_errors_when_no_agent_line() {
        let raw = "I'm not sure how to answer this.";
        let err = parse_classification(raw, &["finance"]).unwrap_err();
        assert!(matches!(err, ClassifierError::Parse(_)));
    }
}
