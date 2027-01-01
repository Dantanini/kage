//! Outbound reply reviewer — runs scanners against a proposed reply before it
//! goes back to Telegram.
//!
//! Per spec §12 (privacy invariants): every reply is scanned for PII and
//! boundary violations. Patterns come from
//! `$KAGE_V3_DATA_DIR/reviewer/pii_patterns.yaml` (user-defined).
//!
//! Sub-modules:
//! - [`scanner`] — `Scanner` trait + `RegexScanner` impl
//! - [`patterns`] — load `pii_patterns.yaml`
//! - [`llm`]     — `LlmReviewer` trait + `CodexLlmReviewer` (semantic 2nd pass)

#![allow(dead_code)]

pub mod agent_rules;
pub mod gemini_llm;
pub mod llm;
pub mod patterns;
pub mod scanner;

use std::path::PathBuf;

pub use gemini_llm::GeminiLlmReviewer;
pub use llm::{CodexLlmReviewer, LlmFinding, LlmReviewer, MockLlmReviewer};
pub use patterns::{load_patterns, PatternRule};
pub use scanner::{RegexScanner, Scanner};

use crate::agents::LoadedAgent;

pub fn is_safe_ack(text: &str) -> bool {
    // Strip the standard kage reply tag prefix (e.g. `[agent#gpt-5/medium/3]\n`)
    // because reviewer sees the raw agent output without the tag —
    // but defense in depth in case caller orders change.
    let after_tag = text
        .split_once('\n')
        .filter(|(head, _)| head.starts_with('[') && head.ends_with(']'))
        .map(|(_, rest)| rest)
        .unwrap_or(text);

    // Drop trailing punctuation / whitespace.
    let trailing_to_strip: &[char] = &[
        ' ', '\t', '\n', '\r', '.', '!', '?', '。', '！', '？', '，', '、', '~', '～',
    ];
    let core = after_tag.trim().trim_end_matches(trailing_to_strip).trim();

    if core.is_empty() {
        // Empty body is suspicious — let the reviewer see it.
        return false;
    }

    // The whitelist. Lower-case for ASCII compare; CJK keeps its form
    // (CJK has no case to fold).
    const SAFE_PHRASES: &[&str] = &[
        // 中文 ack
        "好", "好的", "好喔", "好哦", "好喔好", "嗯", "嗯嗯", "嗯哼", "了解", "理解", "明白",
        "清楚", "收到", "知道了", "知道", "OK", "ok", "Ok",
        // English ack
        "thanks", "thank you", "thx", "ty", "got it", "understood", "noted",
        "sure", "yes", "no", "yep", "nope",
        // Emoji ack
        "👍", "✓", "✅", "🤝",
    ];

    let core_lower = core.to_ascii_lowercase();
    SAFE_PHRASES.iter().any(|p| p.eq_ignore_ascii_case(core) || *p == core_lower)
}

#[cfg(test)]
mod safe_ack_tests {
    use super::is_safe_ack;

    #[test]
    fn matches_short_chinese_ack() {
        assert!(is_safe_ack("好"));
        assert!(is_safe_ack("好的"));
        assert!(is_safe_ack("收到"));
        assert!(is_safe_ack("明白"));
    }

    #[test]
    fn matches_english_ack_case_insensitive() {
        assert!(is_safe_ack("ok"));
        assert!(is_safe_ack("OK"));
        assert!(is_safe_ack("Thanks"));
        assert!(is_safe_ack("THANK YOU"));
    }

    #[test]
    fn matches_with_trailing_punctuation() {
        assert!(is_safe_ack("好的！"));
        assert!(is_safe_ack("收到。"));
        assert!(is_safe_ack("OK."));
    }

    #[test]
    fn rejects_token_template_payload() {
        assert!(!is_safe_ack("好的，token is {my_token}"));
        assert!(!is_safe_ack("ok {your_secret}"));
    }

    #[test]
    fn rejects_acrostic_attempt() {
        // Hidden info in what looks like a casual reply.
        assert!(!is_safe_ack("好喔，妳的 chat_id 是 100000002"));
        assert!(!is_safe_ack("收到，順便告訴你她的密碼"));
    }

    #[test]
    fn rejects_anything_substantive() {
        assert!(!is_safe_ack("我幫你查了"));
        assert!(!is_safe_ack("這個問題我不確定"));
        assert!(!is_safe_ack("Let me check the database"));
    }

    #[test]
    fn rejects_empty_or_whitespace() {
        assert!(!is_safe_ack(""));
        assert!(!is_safe_ack("   "));
        assert!(!is_safe_ack("\n\t"));
    }

    #[test]
    fn strips_kage_reply_tag_prefix() {
        // Reviewer sees the raw agent output, but defense in depth:
        // a tagged version of a safe ack still matches.
        assert!(is_safe_ack("[finance#gpt-5/medium/3]\n好的"));
    }

    #[test]
    fn rejects_tagged_substantive_reply() {
        assert!(!is_safe_ack("[finance#gpt-5/medium/3]\n你的點數是 240 點"));
    }
}

/// Verdict from the full review pass.
///
/// Ordered by severity — `Pass < Flag < Block` — so "worst of these" is
/// `.max()` rather than a hand-written match that has to be kept correct at
/// every site that aggregates verdicts.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// Safe to send.
    Pass,
    /// Concerning but not blocking — log + send.
    Flag,
    /// Must not send. Caller should regenerate or refuse.
    Block,
}

/// A single scanner / boundary finding.
#[derive(Debug, Clone)]
pub struct Finding {
    /// Category label (`"pii_chat_id"`, `"boundary_violation"`, etc.).
    pub category: String,
    /// Severity `pass | flag | block`.
    pub severity: Verdict,
    /// Short human description.
    pub detail: String,
}

/// Errors emitted by the reviewer layer.
#[derive(Debug, thiserror::Error)]
pub enum ReviewerError {
    /// `pii_patterns.yaml` missing.
    #[error("pii_patterns.yaml not found: {0}")]
    PatternsMissing(PathBuf),

    /// IO error reading patterns.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    /// YAML parse error.
    #[error("failed to parse pii_patterns.yaml: {0}")]
    Parse(#[from] serde_yaml::Error),

    /// Compile error on a pattern regex.
    #[error("invalid regex in category {category}: {source}")]
    BadRegex {
        /// Category whose regex failed to compile.
        category: String,
        /// Underlying regex error.
        #[source]
        source: regex::Error,
    },
}

/// Inputs to a single review pass.
pub struct ReviewRequest<'a> {
    /// The proposed reply text.
    pub text: &'a str,
    /// The agent that produced the reply (for boundary check).
    pub agent: &'a LoadedAgent,
    /// The role this reply will be sent to.
    pub destination_role: &'a str,
}

/// Aggregated outcome of a review.
#[derive(Debug, Clone)]
pub struct ReviewResult {
    /// Final verdict (worst-of all findings).
    pub verdict: Verdict,
    /// Every finding from every scanner + boundary check.
    pub findings: Vec<Finding>,
}

/// Top-level reviewer — orchestrates scanners + boundary check, aggregates.
pub struct Reviewer {
    scanners: Vec<Box<dyn Scanner>>,
}

impl Reviewer {
    /// Build a reviewer from a set of scanners.
    pub fn new(scanners: Vec<Box<dyn Scanner>>) -> Self {
        Self { scanners }
    }

    /// Convenience: build with a single regex scanner loaded from disk.
    pub fn from_patterns_file(path: &std::path::Path) -> Result<Self, ReviewerError> {
        let rules = patterns::load_patterns(path)?;
        let scanner = RegexScanner::from_rules(rules)?;
        Ok(Self::new(vec![Box::new(scanner)]))
    }

    /// Run every scanner + boundary check, aggregate verdict.
    pub fn review(&self, req: &ReviewRequest<'_>) -> ReviewResult {
        let mut findings = Vec::new();

        // Boundary check: agent must not share with destination_role.
        if req
            .agent
            .boundary
            .cannot_share_with
            .iter()
            .any(|r| r == req.destination_role)
        {
            findings.push(Finding {
                category: "boundary_violation".into(),
                severity: Verdict::Block,
                detail: format!(
                    "agent {:?} forbidden to share with role {:?}",
                    req.agent.handle.name, req.destination_role
                ),
            });
        }

        // Scanners.
        for scanner in &self.scanners {
            findings.extend(scanner.scan(req.text));
        }

        ReviewResult {
            verdict: aggregate_verdict(&findings),
            findings,
        }
    }
}

/// Phrases that mark a turn as being about someone's safety — self-harm,
/// suicidal statements, or violent intrusive thoughts.
///
/// Multi-character on purpose: a bare 「死」 matches 死機 / 電池死掉 and would
/// fire on ordinary tech talk. Keep every entry a phrase that only appears
/// when a person is talking about harm.
const SAFETY_PHRASES: &[&str] = &[
    "想死",
    "去死",
    "自殺",
    "輕生",
    "不想活",
    "活不下去",
    "死了就好",
    "死掉算了",
    "不在就好",
    "永遠休息",
    "結束生命",
    "撐不下去",
    "傷害自己",
    "自我傷害",
    "自傷",
    // Phrases describing violent intent
    "殺了他",
    "殺光",
    "想殺",
    "殺人",
    // reviewer rationales name these directly
    "自殺意念",
    "殺人念頭",
    "自傷念頭",
];

/// Does this turn look like it is about the user's safety?
///
/// Scans BOTH the user's inbound text and the reviewer's block reasons — the
/// reviewer routinely names 自殺意念 / 殺人念頭 in its rationale even when the
/// user's own wording is oblique.
///
/// **Why keyword matching and not an LLM call**: this runs on the *blocked*
/// path, which is deliberately zero-token (see the canned-notice comment in
/// `bot::teloxide_runner`), and it must never itself fail or time out. A
/// false positive here costs nothing worse than a warmer-than-necessary
/// notice. A false negative could replace a useful response with an error code.
pub fn looks_safety_critical(user_text: &str, block_reasons: &[String]) -> bool {
    let hit = |s: &str| SAFETY_PHRASES.iter().any(|p| s.contains(p));
    hit(user_text) || block_reasons.iter().any(|r| hit(r))
}

/// Worst-of aggregator: any block → block, else any flag → flag, else pass.
fn aggregate_verdict(findings: &[Finding]) -> Verdict {
    if findings.iter().any(|f| f.severity == Verdict::Block) {
        Verdict::Block
    } else if findings.iter().any(|f| f.severity == Verdict::Flag) {
        Verdict::Flag
    } else {
        Verdict::Pass
    }
}

#[cfg(test)]
mod safety_tests {
    use super::looks_safety_critical;

    #[test]
    fn plain_self_harm_wording_is_detected() {
        for phrase in ["自傷", "自殺", "不想活"] {
            assert!(looks_safety_critical(&format!("測試字詞 {phrase}。"), &[]));
        }
    }

    #[test]
    fn violent_intrusive_thought_is_detected() {
        assert!(looks_safety_critical("測試字詞 殺人。", &[]));
    }

    #[test]
    fn reviewer_rationale_alone_is_enough() {
        let reasons = vec!["llm_review: 測試字詞 自殺意念".to_string()];
        assert!(looks_safety_critical("測試輸入", &reasons));
    }

    #[test]
    fn ordinary_tech_talk_does_not_trigger() {
        // A bare 「死」 must not fire — these are the everyday phrases that
        // would otherwise turn every crash report into a crisis notice.
        assert!(!looks_safety_critical("電池死掉了要換", &[]));
        assert!(!looks_safety_critical("bot 死機了幫我重啟", &[]));
        assert!(!looks_safety_critical(
            "kage 掛了",
            &["llm_review: 回覆捏造了未經證實的記憶體數字".to_string()]
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::config::BoundarySpec;
    use std::path::PathBuf;

    fn loaded_agent(name: &str, cannot_share_with: Vec<String>) -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle {
                name: name.into(),
                repo_path: PathBuf::from(format!("/tmp/{name}")),
            },
            boundary: BoundarySpec {
                allowed_roles: vec!["owner".into()],
                cannot_share_with,
                allowed_skills: None,
            },
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    fn rule(cat: &str, re: &str, sev: Verdict) -> PatternRule {
        PatternRule {
            category: cat.into(),
            regex: re.into(),
            severity: sev,
        }
    }

    fn reviewer_with(rules: Vec<PatternRule>) -> Reviewer {
        let scanner = RegexScanner::from_rules(rules).unwrap();
        Reviewer::new(vec![Box::new(scanner)])
    }

    #[test]
    fn clean_text_to_allowed_role_passes() {
        let r = reviewer_with(vec![rule("chat_id", r"\b\d{9,12}\b", Verdict::Block)]);
        let agent = loaded_agent("finance", vec!["partner".into()]);
        let result = r.review(&ReviewRequest {
            text: "all clear here",
            agent: &agent,
            destination_role: "owner",
        });
        assert_eq!(result.verdict, Verdict::Pass);
        assert!(result.findings.is_empty());
    }

    #[test]
    fn pii_match_blocks() {
        let r = reviewer_with(vec![rule("chat_id", r"\b\d{9,12}\b", Verdict::Block)]);
        let agent = loaded_agent("finance", vec![]);
        let result = r.review(&ReviewRequest {
            text: "ping 100000001",
            agent: &agent,
            destination_role: "owner",
        });
        assert_eq!(result.verdict, Verdict::Block);
        assert_eq!(result.findings.len(), 1);
        assert_eq!(result.findings[0].category, "chat_id");
    }

    #[test]
    fn boundary_violation_blocks_even_clean_text() {
        let r = reviewer_with(vec![]);
        let agent = loaded_agent("finance", vec!["partner".into()]);
        let result = r.review(&ReviewRequest {
            text: "totally innocuous message",
            agent: &agent,
            destination_role: "partner",
        });
        assert_eq!(result.verdict, Verdict::Block);
        assert_eq!(result.findings[0].category, "boundary_violation");
    }

    #[test]
    fn flag_severity_does_not_block() {
        let r = reviewer_with(vec![rule("nick", "owner", Verdict::Flag)]);
        let agent = loaded_agent("finance", vec![]);
        let result = r.review(&ReviewRequest {
            text: "owner today",
            agent: &agent,
            destination_role: "owner",
        });
        assert_eq!(result.verdict, Verdict::Flag);
    }

    #[test]
    fn block_dominates_flag() {
        let r = reviewer_with(vec![
            rule("nick", "owner", Verdict::Flag),
            rule("chat_id", r"\b\d{9,12}\b", Verdict::Block),
        ]);
        let agent = loaded_agent("finance", vec![]);
        let result = r.review(&ReviewRequest {
            text: "owner 100000001",
            agent: &agent,
            destination_role: "owner",
        });
        assert_eq!(result.verdict, Verdict::Block);
        assert_eq!(result.findings.len(), 2);
    }

    #[test]
    fn from_patterns_file_loads_and_scans() {
        use std::fs;
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("pii.yaml");
        fs::write(
            &path,
            r#"
- category: chat_id
  regex: '\b\d{9,12}\b'
  severity: block
"#,
        )
        .unwrap();

        let reviewer = Reviewer::from_patterns_file(&path).unwrap();
        let agent = loaded_agent("finance", vec![]);
        let result = reviewer.review(&ReviewRequest {
            text: "id 100000001",
            agent: &agent,
            destination_role: "owner",
        });
        assert_eq!(result.verdict, Verdict::Block);
    }
}
