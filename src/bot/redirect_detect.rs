
use crate::agents::LoadedAgent;

/// Scan `reply` for the standard redirect phrase. Returns the
/// resolved target-agent name when the phrase appears AND the named
/// target is one of `agents`. Otherwise returns `None`.
///
/// `current_agent` is the agent that produced `reply`; it is
/// excluded as a possible target (self-redirect is never useful).
pub fn detect_redirect_target(
    reply: &str,
    current_agent: &str,
    agents: &[LoadedAgent],
) -> Option<String> {
    let bracket_target = extract_bracketed_target(reply)?;
    if bracket_target == current_agent {
        return None;
    }
    if agents.iter().any(|a| a.handle.name == bracket_target) {
        Some(bracket_target)
    } else {
        None
    }
}

/// Pull the agent name out of the redirect phrase. Looks for the
/// literal sentence stem "這個比較適合去" + a name in either `[...]`,
/// `「...」`, or unbracketed (up to the next whitespace), followed by
/// "thread".
///
/// Returns `None` if the phrase is missing or shaped differently.
fn extract_bracketed_target(reply: &str) -> Option<String> {
    // Look for the literal stem first — cheap reject for non-redirect
    // replies, which is 99% of traffic.
    let stem = "這個比較適合去";
    let stem_pos = reply.find(stem)?;
    let tail = &reply[stem_pos + stem.len()..];
    // Skip whitespace after the stem.
    let tail = tail.trim_start();
    // Try `[X]` first.
    if let Some(name) = take_between(tail, '[', ']') {
        return validate_name(&name);
    }
    // Try `「X」`.
    if let Some(name) = take_between(tail, '「', '」') {
        return validate_name(&name);
    }
    // Unbracketed: take chars up to the next whitespace or 'thread'.
    let mut buf = String::new();
    for c in tail.chars() {
        if c.is_whitespace() || c == ',' || c == ',' || c == '。' || c == '.' {
            break;
        }
        if buf.len() >= 64 {
            break;
        }
        buf.push(c);
    }
    validate_name(&buf)
}

fn take_between(s: &str, open: char, close: char) -> Option<String> {
    let start = s.find(open)?;
    let after = &s[start + open.len_utf8()..];
    let end = after.find(close)?;
    Some(after[..end].to_string())
}

fn validate_name(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    Some(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::config::{AgentRouting, BoundarySpec};
    use std::path::PathBuf;

    fn agent(name: &str) -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle {
                name: name.to_string(),
                repo_path: PathBuf::from(format!("./agents/{name}")),
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: AgentRouting::default(),
            thread_id: 1,
        }
    }

    fn loaded() -> Vec<LoadedAgent> {
        vec![agent("旅遊"), agent("財務"), agent("幼兒")]
    }

    #[test]
    fn detects_square_bracket_target() {
        let reply = "這個比較適合去 [財務] thread 問，要我幫你轉一下嗎？";
        let t = detect_redirect_target(reply, "旅遊", &loaded()).unwrap();
        assert_eq!(t, "財務");
    }

    #[test]
    fn detects_corner_bracket_target() {
        let reply = "這個比較適合去「財務」thread 問，要我幫你轉一下嗎？";
        let t = detect_redirect_target(reply, "旅遊", &loaded()).unwrap();
        assert_eq!(t, "財務");
    }

    #[test]
    fn detects_unbracketed_target() {
        let reply = "這個比較適合去 幼兒 thread 問，要我幫你轉嗎";
        let t = detect_redirect_target(reply, "旅遊", &loaded()).unwrap();
        assert_eq!(t, "幼兒");
    }

    #[test]
    fn returns_none_when_target_unknown() {
        let reply = "這個比較適合去 [neverexists] thread 問";
        assert!(detect_redirect_target(reply, "旅遊", &loaded()).is_none());
    }

    #[test]
    fn returns_none_when_phrase_missing() {
        let reply = "Sure, let me help with that.";
        assert!(detect_redirect_target(reply, "旅遊", &loaded()).is_none());
    }

    #[test]
    fn returns_none_for_self_redirect() {
        let reply = "這個比較適合去 [旅遊] thread 問";
        assert!(detect_redirect_target(reply, "旅遊", &loaded()).is_none());
    }

    #[test]
    fn detects_inside_longer_reply() {
        let reply = "嗯，我看了一下你的問題。\n\n這個比較適合去 [財務] thread 問，\
                     要我幫你轉一下嗎？因為這牽涉到投資配置。";
        let t = detect_redirect_target(reply, "旅遊", &loaded()).unwrap();
        assert_eq!(t, "財務");
    }

    #[test]
    fn rejects_pathological_long_unbracketed() {
        // 200-char name shouldn't match — guard against runaway.
        let long = "a".repeat(200);
        let reply = format!("這個比較適合去 {long} thread 問");
        assert!(detect_redirect_target(&reply, "旅遊", &loaded()).is_none());
    }
}
