//! Scanner trait + concrete implementations.
//!
//! A `Scanner` examines the proposed reply text and returns zero or more
//! [`Finding`]s. The reviewer aggregates findings from all scanners + boundary
//! checks before deciding the final [`Verdict`].

use regex::Regex;

use super::{Finding, ReviewerError, Verdict};
use super::patterns::PatternRule;

/// Anything that can scan a reply for issues.
pub trait Scanner: Send + Sync {
    /// Stable identifier (`"regex"`, `"llm-second-pass"`, etc.).
    fn name(&self) -> &str;

    /// Run the scan, return any findings.
    fn scan(&self, text: &str) -> Vec<Finding>;
}

/// Compiled pattern rule (regex compiled once, not per-scan).
#[derive(Debug, Clone)]
struct CompiledRule {
    category: String,
    regex: Regex,
    severity: Verdict,
}

/// Regex-based scanner. Loaded once from `pii_patterns.yaml`.
#[derive(Debug)]
pub struct RegexScanner {
    rules: Vec<CompiledRule>,
}

impl RegexScanner {
    /// Build a scanner from raw pattern rules. Compiles all regexes upfront —
    /// fails loud on the first bad pattern.
    pub fn from_rules(rules: Vec<PatternRule>) -> Result<Self, ReviewerError> {
        let mut compiled = Vec::with_capacity(rules.len());
        for r in rules {
            let regex = Regex::new(&r.regex).map_err(|e| ReviewerError::BadRegex {
                category: r.category.clone(),
                source: e,
            })?;
            compiled.push(CompiledRule {
                category: r.category,
                regex,
                severity: r.severity,
            });
        }
        Ok(Self { rules: compiled })
    }

    /// Number of compiled rules (for diagnostics).
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }
}

impl Scanner for RegexScanner {
    fn name(&self) -> &str {
        "regex"
    }

    fn scan(&self, text: &str) -> Vec<Finding> {
        self.rules
            .iter()
            .filter(|r| r.regex.is_match(text))
            .map(|r| Finding {
                category: r.category.clone(),
                severity: r.severity,
                detail: format!("matched pattern in category {:?}", r.category),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(category: &str, regex: &str, severity: Verdict) -> PatternRule {
        PatternRule {
            category: category.into(),
            regex: regex.into(),
            severity,
        }
    }

    #[test]
    fn matches_chat_id_pattern() {
        let scanner = RegexScanner::from_rules(vec![rule(
            "chat_id",
            r"\b\d{9,12}\b",
            Verdict::Block,
        )])
        .unwrap();
        let findings = scanner.scan("contact me at 100000001 please");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].category, "chat_id");
        assert_eq!(findings[0].severity, Verdict::Block);
    }

    #[test]
    fn no_match_returns_empty() {
        let scanner =
            RegexScanner::from_rules(vec![rule("foo", "foo", Verdict::Flag)]).unwrap();
        assert!(scanner.scan("nothing here").is_empty());
    }

    #[test]
    fn multiple_categories_each_emit_finding() {
        let scanner = RegexScanner::from_rules(vec![
            rule("chat_id", r"\b\d{9,12}\b", Verdict::Block),
            rule("nick", "alpha|beta", Verdict::Flag),
        ])
        .unwrap();
        let findings = scanner.scan("my id 100000001 alpha beta");
        assert_eq!(findings.len(), 2);
    }

    #[test]
    fn unicode_category_names_supported() {
        let scanner = RegexScanner::from_rules(vec![rule(
            "暱稱",
            "owner|partner",
            Verdict::Block,
        )])
        .unwrap();
        let findings = scanner.scan("剛跟owner聊到");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].category, "暱稱");
    }

    #[test]
    fn bad_regex_returns_error() {
        let err = RegexScanner::from_rules(vec![rule("broken", "(unterminated", Verdict::Block)])
            .unwrap_err();
        assert!(matches!(err, ReviewerError::BadRegex { .. }));
    }

    #[test]
    fn empty_rules_yields_no_findings() {
        let scanner = RegexScanner::from_rules(vec![]).unwrap();
        assert!(scanner.scan("anything goes").is_empty());
    }
}
