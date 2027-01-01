
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use super::writer::Origin;

/// Memory entry classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryType {
    /// Profile of a person / object / system.
    Profile,
    /// Event / decision / observation.
    Event,
    /// Rule / calibration / "don't do X".
    Rule,
    /// Point-in-time snapshot (state).
    Snapshot,
    /// Pointer to external resource.
    Reference,
}

/// Strongly-typed frontmatter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frontmatter {
    /// Short title, ~30 chars.
    pub name: String,
    /// One-line description for future relevance scoring, ~150 chars.
    pub description: String,
    /// Memory classification.
    #[serde(rename = "type")]
    pub entry_type: EntryType,
    pub origin: Origin,
    /// ISO 8601 timestamp with timezone.
    pub created_at: DateTime<FixedOffset>,
    /// Owning agent name.
    pub agent: String,
}

/// Parsed file: frontmatter + body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFile {
    /// Strongly-typed frontmatter.
    pub meta: Frontmatter,
    /// Markdown body (everything after the closing `---`).
    pub body: String,
}

/// Errors emitted while parsing frontmatter.
#[derive(Debug, thiserror::Error)]
pub enum FrontmatterError {
    /// File has no `---` block at the start.
    #[error("no frontmatter block found")]
    Missing,

    /// Frontmatter found but YAML parse failed.
    #[error("YAML parse failed: {0}")]
    Parse(#[from] serde_yaml::Error),

    /// One or more required fields missing or invalid.
    #[error("validation failed: {0}")]
    Validation(String),
}

const FENCE: &str = "---\n";

/// Parse a markdown file with YAML frontmatter into `(meta, body)`.
///
/// Strips the conventional single blank line separator between the closing
/// `---` and the body, so a `render → parse` round-trip preserves the body.
pub fn parse(text: &str) -> Result<ParsedFile, FrontmatterError> {
    let rest = text.strip_prefix(FENCE).ok_or(FrontmatterError::Missing)?;
    let end = rest
        .find("\n---\n")
        .or_else(|| {
            // Allow file ending exactly at `---` with no trailing newline.
            if rest.trim_end().ends_with("---") {
                Some(rest.trim_end().rfind("---").unwrap_or(0).saturating_sub(1))
            } else {
                None
            }
        })
        .ok_or(FrontmatterError::Missing)?;

    let yaml_block = &rest[..end];
    let meta: Frontmatter = serde_yaml::from_str(yaml_block)?;

    let mut body = &rest[end + "\n---\n".len()..];
    if let Some(stripped) = body.strip_prefix('\n') {
        body = stripped;
    }
    Ok(ParsedFile {
        meta,
        body: body.to_string(),
    })
}

/// Render a `(meta, body)` pair back to markdown with YAML frontmatter.
pub fn render(meta: &Frontmatter, body: &str) -> Result<String, FrontmatterError> {
    let yaml = serde_yaml::to_string(meta)?;
    Ok(format!("---\n{}---\n\n{}", yaml, body))
}

/// Validate a parsed frontmatter beyond what serde catches.
///
/// Returns a list of human-readable problems; empty list = valid.
pub fn validate(meta: &Frontmatter) -> Vec<String> {
    let mut errors = Vec::new();
    if meta.name.trim().is_empty() {
        errors.push("name must not be empty".into());
    }
    if meta.description.trim().is_empty() {
        errors.push("description must not be empty".into());
    }
    if meta.agent.trim().is_empty() {
        errors.push("agent must not be empty".into());
    }
    if meta.name.chars().count() > 60 {
        errors.push("name should be <= 60 chars".into());
    }
    if meta.description.chars().count() > 200 {
        errors.push("description should be <= 200 chars".into());
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn taipei() -> FixedOffset {
        FixedOffset::east_opt(8 * 3600).unwrap()
    }

    fn sample_meta() -> Frontmatter {
        Frontmatter {
            name: "test entry".into(),
            description: "one-line description".into(),
            entry_type: EntryType::Event,
            origin: Origin::Owner,
            created_at: taipei().with_ymd_and_hms(2026, 5, 10, 13, 30, 0).unwrap(),
            agent: "finance".into(),
        }
    }

    #[test]
    fn parse_valid_file() {
        let text = "---\n\
            name: test\n\
            description: hello\n\
            type: event\n\
            origin: owner\n\
            created_at: 2026-05-10T13:30:00+08:00\n\
            agent: finance\n\
            ---\n\
            \n\
            body line 1\n";
        let parsed = parse(text).expect("parse");
        assert_eq!(parsed.meta.name, "test");
        assert_eq!(parsed.meta.entry_type, EntryType::Event);
        assert_eq!(parsed.meta.origin, Origin::Owner);
        assert_eq!(parsed.meta.agent, "finance");
        assert_eq!(parsed.body, "body line 1\n");
    }

    #[test]
    fn parse_missing_frontmatter_errors() {
        let text = "no frontmatter here\n";
        let err = parse(text).unwrap_err();
        assert!(matches!(err, FrontmatterError::Missing));
    }

    #[test]
    fn parse_invalid_origin_errors() {
        let text = "---\n\
            name: test\n\
            description: hello\n\
            type: event\n\
            origin: claude\n\
            created_at: 2026-05-10T13:30:00+08:00\n\
            agent: finance\n\
            ---\n\
            body\n";
        let err = parse(text).unwrap_err();
        assert!(matches!(err, FrontmatterError::Parse(_)));
    }

    #[test]
    fn render_then_parse_roundtrip() {
        let meta = sample_meta();
        let body = "## body\n內容測試\n";
        let text = render(&meta, body).unwrap();
        let parsed = parse(&text).unwrap();
        assert_eq!(parsed.meta, meta);
        assert_eq!(parsed.body, body);
    }

    #[test]
    fn validate_accepts_well_formed_meta() {
        assert_eq!(validate(&sample_meta()), Vec::<String>::new());
    }

    #[test]
    fn validate_rejects_empty_name() {
        let mut m = sample_meta();
        m.name = "  ".into();
        let errs = validate(&m);
        assert!(errs.iter().any(|e| e.contains("name must not be empty")));
    }

    #[test]
    fn validate_rejects_overlong_name() {
        let mut m = sample_meta();
        m.name = "x".repeat(70);
        let errs = validate(&m);
        assert!(errs.iter().any(|e| e.contains("<= 60 chars")));
    }

    #[test]
    fn validate_rejects_empty_agent() {
        let mut m = sample_meta();
        m.agent = "".into();
        let errs = validate(&m);
        assert!(errs.iter().any(|e| e.contains("agent must not be empty")));
    }

    #[test]
    fn render_preserves_origin_field() {
        let mut m = sample_meta();
        m.origin = Origin::Ai;
        let text = render(&m, "x").unwrap();
        assert!(text.contains("origin: ai"));
    }

    #[test]
    fn render_uses_lowercase_type() {
        let mut m = sample_meta();
        m.entry_type = EntryType::Rule;
        let text = render(&m, "x").unwrap();
        assert!(text.contains("type: rule"));
    }
}
