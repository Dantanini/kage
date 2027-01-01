
use serde::{Deserialize, Serialize};

/// Effort tier for an agent dispatch.
///
/// `L1` = fastest / cheapest, `L5` = most capable / slowest. Per-dispatcher
/// mapping (model + reasoning args) lives in each `*_dispatcher.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub enum EffortLevel {
    /// L1 — fastest. Default for trivial routing / classification tasks.
    L1 = 1,
    /// L2 — fast, light reasoning.
    L2 = 2,
    /// L3 — balanced (default for most agents).
    L3 = 3,
    /// L4 — high reasoning, slow.
    L4 = 4,
    /// L5 — maximum reasoning, slowest.
    L5 = 5,
}

impl EffortLevel {
    /// Numeric tier (1..=5).
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parse a `/L<n>` prefix from the start of a message. If present, returns
    /// `(level, rest_of_text)` with the prefix and following whitespace
    /// stripped. If absent or malformed, returns `None`.
    ///
    /// Accepted forms: `/L1` ... `/L5`, `/L4 your question`, `/L 4 ...`,
    /// `/level 4 ...`. Case-insensitive on the `L`/`level` keyword.
    ///
    /// Audit follow-up #58 (A-3): switched from hand-rolled char-by-char
    /// parsing to a single compiled regex. Same accepted forms, same
    /// outputs — fewer edge cases to maintain. Pure-Rust both before and
    /// after; no LLM was ever involved in this parser.
    pub fn parse_prefix(text: &str) -> Option<(Self, &str)> {
        let re = effort_prefix_re();
        let caps = re.captures(text)?;
        let whole = caps.get(0)?;
        let digit_str = caps.get(1)?.as_str();
        let n: u8 = digit_str.parse().ok()?;
        let level = Self::from_u8(n)?;
        Some((level, &text[whole.end()..]))
    }

    /// Convert a `u8` (1..=5) into an `EffortLevel`. Anything outside the
    /// range → `None`.
    pub fn from_u8(n: u8) -> Option<Self> {
        match n {
            1 => Some(Self::L1),
            2 => Some(Self::L2),
            3 => Some(Self::L3),
            4 => Some(Self::L4),
            5 => Some(Self::L5),
            _ => None,
        }
    }
}

/// Compiled-once regex matching the `/L<n>` / `/level <n>` prefix forms
/// accepted by [`EffortLevel::parse_prefix`]. The match captures the
/// digit; the match's `.end()` is where the user's actual message
/// starts (any trailing whitespace already consumed).
///
/// Forms covered:
/// - `/L4` (compact, no rest) → match ends at end of string
/// - `/L4 hello` → match ends just after the space, rest = "hello"
/// - `/L 4 hi`, `/level 4 hi` → same shape, optional space + keyword
/// - Case-insensitive on the `L`/`level` keyword (`(?i:l(?:evel)?)`)
/// - Leading whitespace allowed (`^[ \t]*`)
fn effort_prefix_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"^[ \t]*/(?i:l(?:evel)?)[ \t]*([1-5])(?:[ \t]+|$)")
            .expect("effort prefix regex compiles at boot")
    })
}

impl Default for EffortLevel {
    /// Default = L3 (balanced). Used when neither agent config nor user
    /// override specifies a level.
    fn default() -> Self {
        Self::L3
    }
}

impl From<EffortLevel> for u8 {
    fn from(l: EffortLevel) -> Self {
        l.as_u8()
    }
}

impl TryFrom<u8> for EffortLevel {
    type Error = String;
    fn try_from(n: u8) -> Result<Self, Self::Error> {
        Self::from_u8(n).ok_or_else(|| format!("effort level out of range: {n} (expected 1..=5)"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_l3() {
        assert_eq!(EffortLevel::default(), EffortLevel::L3);
    }

    #[test]
    fn from_u8_in_range() {
        assert_eq!(EffortLevel::from_u8(1), Some(EffortLevel::L1));
        assert_eq!(EffortLevel::from_u8(5), Some(EffortLevel::L5));
    }

    #[test]
    fn from_u8_out_of_range() {
        assert_eq!(EffortLevel::from_u8(0), None);
        assert_eq!(EffortLevel::from_u8(6), None);
    }

    #[test]
    fn as_u8_roundtrip() {
        for n in 1..=5u8 {
            let l = EffortLevel::from_u8(n).unwrap();
            assert_eq!(l.as_u8(), n);
        }
    }

    #[test]
    fn parse_prefix_compact() {
        let (l, rest) = EffortLevel::parse_prefix("/L4 hello world").unwrap();
        assert_eq!(l, EffortLevel::L4);
        assert_eq!(rest, "hello world");
    }

    #[test]
    fn parse_prefix_compact_no_space() {
        let (l, rest) = EffortLevel::parse_prefix("/L5").unwrap();
        assert_eq!(l, EffortLevel::L5);
        assert_eq!(rest, "");
    }

    #[test]
    fn parse_prefix_lowercase() {
        let (l, rest) = EffortLevel::parse_prefix("/l3 question").unwrap();
        assert_eq!(l, EffortLevel::L3);
        assert_eq!(rest, "question");
    }

    #[test]
    fn parse_prefix_level_form() {
        let (l, rest) = EffortLevel::parse_prefix("/level 4 hi").unwrap();
        assert_eq!(l, EffortLevel::L4);
        assert_eq!(rest, "hi");
    }

    #[test]
    fn parse_prefix_l_space_form() {
        let (l, rest) = EffortLevel::parse_prefix("/L 2 hello").unwrap();
        assert_eq!(l, EffortLevel::L2);
        assert_eq!(rest, "hello");
    }

    #[test]
    fn parse_prefix_invalid_level() {
        assert_eq!(EffortLevel::parse_prefix("/L6 hi"), None);
        assert_eq!(EffortLevel::parse_prefix("/L0 hi"), None);
    }

    #[test]
    fn parse_prefix_no_match() {
        assert_eq!(EffortLevel::parse_prefix("hello"), None);
        assert_eq!(EffortLevel::parse_prefix("/help"), None);
        assert_eq!(EffortLevel::parse_prefix(""), None);
    }

    #[test]
    fn parse_prefix_leading_whitespace_ok() {
        let (l, rest) = EffortLevel::parse_prefix("  /L1 trim me").unwrap();
        assert_eq!(l, EffortLevel::L1);
        assert_eq!(rest, "trim me");
    }

    #[test]
    fn try_from_u8_error_message() {
        let e = EffortLevel::try_from(7u8).unwrap_err();
        assert!(e.contains("7"));
    }

    #[test]
    fn serde_roundtrip() {
        let l = EffortLevel::L4;
        let s = serde_json::to_string(&l).unwrap();
        assert_eq!(s, "4");
        let back: EffortLevel = serde_json::from_str(&s).unwrap();
        assert_eq!(back, l);
    }
}
