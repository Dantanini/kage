//! LLM classifier for ambiguous messages.
//!
//! When keyword routing produces no clear winner, the router calls a
//! `Classifier` to ask an LLM "which agent does this belong to?".
//!
//! Default impl is `OpenAiClassifier` (gpt-5-mini per config). Tests use
//! `MockClassifier` to avoid live HTTP.

use async_trait::async_trait;

/// Classifier output.
#[derive(Debug, Clone)]
pub struct Classification {
    /// Most likely agent name.
    pub agent: String,
    /// 0.0–1.0 confidence.
    pub confidence: f32,
}

/// Errors emitted by the classifier.
#[derive(Debug, thiserror::Error)]
pub enum ClassifierError {
    /// HTTP / network error.
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    /// API returned non-success.
    #[error("API error: {0}")]
    Api(String),

    /// Response did not parse as expected.
    #[error("response parse error: {0}")]
    Parse(String),

    /// Returned agent name not in candidate list.
    #[error("classifier picked unknown agent {0:?}")]
    UnknownAgent(String),
}

impl ClassifierError {
    /// Which kind of failure this is, in a word that is safe to log. The
    /// message itself is not: a backend's error output can repeat the prompt
    /// it was given — the user's text and the topic directory.
    pub fn kind(&self) -> &'static str {
        match self {
            ClassifierError::Http(_) => "http",
            ClassifierError::Api(_) => "api",
            ClassifierError::Parse(_) => "parse",
            ClassifierError::UnknownAgent(_) => "unknown-agent",
        }
    }
}

/// Anything that can map a free-form message to (agent, confidence).
#[async_trait]
pub trait Classifier: Send + Sync {
    /// Classify `text` against the named candidate agents. Implementations
    /// MUST return an agent from `candidates` or `Err(UnknownAgent)`.
    async fn classify(
        &self,
        text: &str,
        candidates: &[&str],
    ) -> Result<Classification, ClassifierError>;
}

/// Test double — returns the configured (agent, confidence) without network.
pub struct MockClassifier {
    /// Pre-canned response.
    pub response: Result<Classification, ClassifierError>,
}

impl MockClassifier {
    /// Build a mock that returns `(agent, confidence)`.
    pub fn returning(agent: &str, confidence: f32) -> Self {
        Self {
            response: Ok(Classification {
                agent: agent.into(),
                confidence,
            }),
        }
    }
}

#[async_trait]
impl Classifier for MockClassifier {
    async fn classify(
        &self,
        _text: &str,
        candidates: &[&str],
    ) -> Result<Classification, ClassifierError> {
        match &self.response {
            Ok(c) => {
                if candidates.iter().any(|cand| *cand == c.agent.as_str()) {
                    Ok(c.clone())
                } else {
                    Err(ClassifierError::UnknownAgent(c.agent.clone()))
                }
            }
            Err(_) => Err(ClassifierError::Api("mock error".into())),
        }
    }
}

/// OpenAI-compatible classifier (gpt-5-mini, etc.). Stub for now —
/// wire-up lands when the bot is actually deployed (R13+).
pub struct OpenAiClassifier {
    /// Base URL (e.g. `https://api.openai.com/v1`).
    pub base_url: String,
    /// Model name (e.g. `gpt-5-mini`).
    pub model: String,
    /// API key.
    pub api_key: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mock_returns_configured_agent() {
        let mock = MockClassifier::returning("finance", 0.9);
        let result = mock.classify("buy more demo1", &["finance", "baby"]).await.unwrap();
        assert_eq!(result.agent, "finance");
        assert_eq!(result.confidence, 0.9);
    }

    #[test]
    fn each_kind_of_failure_has_its_own_word_and_none_carries_the_message() {
        let private = "user text and topic directory";
        let kinds = [
            ClassifierError::Api(private.into()).kind(),
            ClassifierError::Parse(private.into()).kind(),
            ClassifierError::UnknownAgent(private.into()).kind(),
        ];
        assert_eq!(kinds, ["api", "parse", "unknown-agent"]);
    }

    #[tokio::test]
    async fn mock_rejects_agent_not_in_candidates() {
        let mock = MockClassifier::returning("ghost", 0.5);
        let err = mock
            .classify("anything", &["finance", "baby"])
            .await
            .unwrap_err();
        assert!(matches!(err, ClassifierError::UnknownAgent(_)));
    }
}
