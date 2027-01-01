//! Loader for `pii_patterns.yaml` from the data dir.
//!
//! Patterns are user-defined (chat IDs, nicknames, sensitive numbers etc.).
//! Framework only knows the schema, never the values.
//!
//! Schema:
//! ```yaml
//! - category: pii_chat_id
//!   regex: '\b\d{9,12}\b'
//!   severity: block
//! - category: nickname
//!   regex: 'owner|partner'
//!   severity: block
//! ```

use std::fs;
use std::path::Path;

use super::ReviewerError;

/// One pattern entry (regex + category + default severity), pre-compile.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PatternRule {
    /// Category name (e.g. `"pii_chat_id"`).
    pub category: String,
    /// Regex source (compiled lazily by [`crate::reviewer::scanner::RegexScanner`]).
    pub regex: String,
    /// Severity to emit when matched.
    pub severity: super::Verdict,
}

/// Load + parse a `pii_patterns.yaml` file. Empty file → empty Vec.
pub fn load_patterns(path: &Path) -> Result<Vec<PatternRule>, ReviewerError> {
    if !path.exists() {
        return Err(ReviewerError::PatternsMissing(path.to_path_buf()));
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let rules: Vec<PatternRule> = serde_yaml::from_str(&raw)?;
    Ok(rules)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reviewer::Verdict;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn loads_valid_patterns() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("pii.yaml");
        fs::write(
            &path,
            r#"
- category: chat_id
  regex: '\b\d{9,12}\b'
  severity: block
- category: nickname
  regex: 'foo|bar'
  severity: flag
"#,
        )
        .unwrap();

        let rules = load_patterns(&path).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].category, "chat_id");
        assert_eq!(rules[0].severity, Verdict::Block);
        assert_eq!(rules[1].severity, Verdict::Flag);
    }

    #[test]
    fn empty_file_returns_empty_vec() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("empty.yaml");
        fs::write(&path, "").unwrap();
        assert!(load_patterns(&path).unwrap().is_empty());
    }

    #[test]
    fn missing_file_errors() {
        let dir = TempDir::new().unwrap();
        let err = load_patterns(&dir.path().join("nope.yaml")).unwrap_err();
        assert!(matches!(err, ReviewerError::PatternsMissing(_)));
    }

    #[test]
    fn malformed_yaml_errors() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bad.yaml");
        fs::write(&path, "this: is: bad: [").unwrap();
        assert!(matches!(
            load_patterns(&path).unwrap_err(),
            ReviewerError::Parse(_)
        ));
    }
}
