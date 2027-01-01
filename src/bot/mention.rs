
use std::collections::HashMap;

use crate::config::RoleSpec;

/// Result of expanding `{{mention:role}}` placeholders in an agent
/// reply.
pub struct MentionExpansion {
    /// Reply text with placeholders substituted + non-placeholder text
    /// HTML-escaped so `<`, `>`, `&` in agent prose don't break the
    /// parser when sent with `parse_mode=HTML`.
    pub text: String,
    /// True when at least one placeholder was substituted. Callers
    /// should send with `parse_mode=HTML` only when this is set —
    /// otherwise the escape-pass produces text with `&lt;` etc. that
    /// TG would render as literal entities for plain-text sends.
    pub had_mentions: bool,
}

/// Substitute every `{{mention:<role>}}` in `text` with the
/// corresponding TG mention markup, HTML-escaping the surrounding
/// prose so the result is safe to send with `parse_mode=HTML`.
///
/// Substitution table (per role lookup):
/// - role has `user_id` → `<a href="tg://user?id=ID">display_name</a>`
///   (pings the user even without a public @username — works for
///   profile-private accounts).
/// - role has `username` only → `@username` (TG auto-links).
/// - role has neither → fallback to `@<role>` literal, no link.
/// - unknown role → leave the placeholder unchanged so the agent can
///   see its own typo in the rendered reply.
pub fn expand_mention_placeholders(
    text: &str,
    roles: &HashMap<String, RoleSpec>,
) -> MentionExpansion {
    // Two-pass scan: walk the input, emit escaped chunks + substituted
    // mentions. Avoids a regex dependency and keeps allocations
    // bounded. The placeholder shape is `{{mention:<role-key>}}` where
    // role-key matches `[A-Za-z_][A-Za-z0-9_-]*` (Mem0 keys + a dash
    // for compound roles).
    let mut out = String::with_capacity(text.len() + 32);
    let mut had_mentions = false;
    let mut rest = text;

    while let Some(start) = rest.find("{{mention:") {
        // Escape the prefix (everything before the placeholder).
        append_escaped(&mut out, &rest[..start]);

        // Find the closing `}}`. Search from just after the opening
        // marker so a literal `}}` in user text can't confuse us.
        let after_open = &rest[start + "{{mention:".len()..];
        let Some(close_rel) = after_open.find("}}") else {
            // Malformed — no closing brace. Emit the opener literally
            // (escaped) and continue from one char past `{{` so we
            // don't loop forever.
            append_escaped(&mut out, "{{");
            rest = &rest[start + 2..];
            continue;
        };
        let role_key = &after_open[..close_rel];

        // Validate role key shape so a stray `{{mention: ... }}` with
        // unexpected chars (whitespace, punctuation) doesn't pretend
        // to be a placeholder. If it doesn't look like a key, emit it
        // raw and continue.
        if !is_valid_role_key(role_key) {
            append_escaped(&mut out, &rest[start..start + "{{mention:".len() + close_rel + 2]);
            rest = &rest[start + "{{mention:".len() + close_rel + 2..];
            continue;
        }

        if let Some(role) = roles.get(role_key) {
            let display = role
                .display_name
                .clone()
                .unwrap_or_else(|| role_key.to_string());
            let display_escaped = html_escape(&display);
            if let Some(uid) = role.user_id {
                out.push_str(&format!(
                    "<a href=\"tg://user?id={uid}\">{display_escaped}</a>"
                ));
                had_mentions = true;
            } else if let Some(uname) = &role.username {
                // No user_id known — fall back to bare @username.
                // Still counts as a mention so callers send with HTML
                // parse_mode (consistent rendering with the link path).
                out.push_str(&format!("@{}", html_escape(uname)));
                had_mentions = true;
            } else {
                // Role known but has neither user_id nor username.
                // Emit a non-linking @-prefix so the agent at least
                // gestures at the right person.
                out.push_str(&format!("@{display_escaped}"));
                had_mentions = true;
            }
        } else {
            // Unknown role — preserve the placeholder so the agent
            // can spot its typo. Escape so HTML parsing doesn't
            // misread `{{mention:foo}}` as anything special.
            append_escaped(&mut out, &rest[start..start + "{{mention:".len() + close_rel + 2]);
        }

        rest = &rest[start + "{{mention:".len() + close_rel + 2..];
    }

    // Tail.
    append_escaped(&mut out, rest);

    MentionExpansion {
        text: out,
        had_mentions,
    }
}

/// Build the "Known users" block for inclusion in the agent's
/// developer instructions / system prompt. Teaches the agent the
/// `{{mention:role}}` syntax + lists every known role with its
/// display name and (when public) TG username so the agent can choose
/// natural prose like "Hi @SomeFriend …" without guessing IDs.
///
/// Returns an empty string when `roles` is empty so the caller can
/// concat unconditionally without trailing whitespace.
pub fn format_known_users_block(roles: &HashMap<String, RoleSpec>) -> String {
    if roles.is_empty() {
        return String::new();
    }
    let mut s = String::with_capacity(512);
    s.push_str("== Known users (mention syntax) ==\n");
    s.push_str(
        "Wrap a user reference in `{{mention:<role>}}` to ping them on TG. \
         kage substitutes the placeholder with a real `<a>` link that \
         notifies the user, even if they have no public @username. Plain \
         text like `@SomeDisplayName` does NOT ping anyone (TG only auto-links ASCII \
         usernames).\n\n",
    );
    let mut keys: Vec<&String> = roles.keys().collect();
    keys.sort();
    for key in keys {
        let role = &roles[key];
        let display = role.display_name.as_deref().unwrap_or(key);
        let uid = role
            .user_id
            .map(|i| i.to_string())
            .unwrap_or_else(|| "(catch-all, no user_id)".into());
        let uname = role
            .username
            .as_deref()
            .map(|u| format!(" / @{u}"))
            .unwrap_or_default();
        s.push_str(&format!(
            "- `{{{{mention:{key}}}}}` → {display} (user_id={uid}{uname})\n"
        ));
    }
    s.push('\n');
    s
}

fn is_valid_role_key(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut chars = s.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

fn append_escaped(buf: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '<' => buf.push_str("&lt;"),
            '>' => buf.push_str("&gt;"),
            '&' => buf.push_str("&amp;"),
            _ => buf.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RoleSpec;

    fn roles() -> HashMap<String, RoleSpec> {
        let mut m = HashMap::new();
        m.insert(
            "owner".into(),
            RoleSpec {
                chat_id: -1,
                user_id: Some(100000001),
                full_access: true,
                scope: vec![],
                display_name: Some("Alice".into()),
                username: Some("alice_owner".into()),
            },
        );
        m.insert(
            "partner".into(),
            RoleSpec {
                chat_id: -1,
                user_id: Some(100000002),
                full_access: false,
                scope: vec![],
                display_name: Some("Bob".into()),
                username: Some("bob_partner".into()),
            },
        );
        m.insert(
            "no_id".into(),
            RoleSpec {
                chat_id: -1,
                user_id: None,
                full_access: false,
                scope: vec![],
                display_name: Some("Guest".into()),
                username: Some("anon123".into()),
            },
        );
        m
    }

    #[test]
    fn expands_known_role_with_user_id() {
        let e = expand_mention_placeholders("早安 {{mention:partner}} 今天好嗎", &roles());
        assert!(e.had_mentions);
        assert!(e.text.contains("<a href=\"tg://user?id=100000002\">Bob</a>"));
        assert!(e.text.starts_with("早安 "));
    }

    #[test]
    fn falls_back_to_username_when_no_user_id() {
        let e = expand_mention_placeholders("hi {{mention:no_id}}", &roles());
        assert!(e.had_mentions);
        assert!(e.text.contains("@anon123"));
    }

    #[test]
    fn preserves_unknown_role_placeholder() {
        let e = expand_mention_placeholders("hi {{mention:nobody}}", &roles());
        assert!(!e.had_mentions);
        // Escape leaves {{}} untouched but preserves the literal text.
        assert!(e.text.contains("{{mention:nobody}}"));
    }

    #[test]
    fn malformed_placeholder_passes_through() {
        let e = expand_mention_placeholders("oops {{mention:partner with space}}", &roles());
        assert!(!e.had_mentions);
        // The whole bogus placeholder should appear in the output —
        // escaped if it contained <>&, but plain ASCII here.
        assert!(e.text.contains("partner with space"));
    }

    #[test]
    fn escapes_html_chars_in_surrounding_prose() {
        let e = expand_mention_placeholders("3 < 4 & 5 > 2", &roles());
        assert!(!e.had_mentions);
        assert_eq!(e.text, "3 &lt; 4 &amp; 5 &gt; 2");
    }

    #[test]
    fn escapes_html_chars_in_display_name() {
        let mut r = roles();
        r.get_mut("partner").unwrap().display_name = Some("Bob<x>".into());
        let e = expand_mention_placeholders("{{mention:partner}}", &r);
        assert!(e.text.contains("Bob&lt;x&gt;"));
        // The href itself stays clean (we don't run user_id through escape).
        assert!(e.text.contains("tg://user?id=100000002"));
    }

    #[test]
    fn multiple_placeholders_in_one_message() {
        let e = expand_mention_placeholders(
            "{{mention:owner}} 跟 {{mention:partner}} 都收到了",
            &roles(),
        );
        assert!(e.had_mentions);
        assert!(e.text.contains("tg://user?id=100000001"));
        assert!(e.text.contains("tg://user?id=100000002"));
    }

    #[test]
    fn unopened_close_brace_does_not_crash() {
        let e = expand_mention_placeholders("a}}b", &roles());
        assert_eq!(e.text, "a}}b");
        assert!(!e.had_mentions);
    }

    #[test]
    fn open_without_close_emits_literal() {
        let e = expand_mention_placeholders("oh {{mention:partner", &roles());
        // Couldn't find closing }} → emits the {{ literally + continues.
        // We don't try to recover gracefully beyond "don't crash".
        assert!(!e.had_mentions);
        assert_eq!(e.text, "oh {{mention:partner");
    }

    #[test]
    fn empty_input_is_empty_output() {
        let e = expand_mention_placeholders("", &roles());
        assert_eq!(e.text, "");
        assert!(!e.had_mentions);
    }

    #[test]
    fn no_placeholders_just_escapes() {
        let e = expand_mention_placeholders("正常對話，沒人 tag", &roles());
        assert_eq!(e.text, "正常對話，沒人 tag");
        assert!(!e.had_mentions);
    }

    #[test]
    fn known_users_block_lists_each_role_with_syntax() {
        let block = format_known_users_block(&roles());
        assert!(block.contains("{{mention:owner}}"));
        assert!(block.contains("{{mention:partner}}"));
        assert!(block.contains("Alice"));
        assert!(block.contains("Bob"));
        assert!(block.contains("100000001"));
        assert!(block.contains("100000002"));
        assert!(block.contains("@alice_owner"));
        assert!(block.contains("@bob_partner"));
    }

    #[test]
    fn known_users_block_empty_for_empty_roles() {
        assert_eq!(format_known_users_block(&HashMap::new()), "");
    }

    #[test]
    fn known_users_block_falls_back_to_role_key_when_no_display_name() {
        let mut m = HashMap::new();
        m.insert(
            "child".into(),
            RoleSpec {
                chat_id: -1,
                user_id: Some(42),
                full_access: false,
                scope: vec![],
                display_name: None,
                username: None,
            },
        );
        let block = format_known_users_block(&m);
        assert!(block.contains("→ child (user_id=42"));
    }

    #[test]
    fn role_key_validation_rejects_whitespace_and_punct() {
        assert!(is_valid_role_key("owner"));
        assert!(is_valid_role_key("partner-2"));
        assert!(is_valid_role_key("_underscore"));
        assert!(!is_valid_role_key(""));
        assert!(!is_valid_role_key("1bad"));
        assert!(!is_valid_role_key("with space"));
        assert!(!is_valid_role_key("dot.in"));
    }
}
