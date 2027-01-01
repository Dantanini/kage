//! Shared paragraph/sentence-start rule for reply filtering and nightly detection.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::ops::Range;
use std::path::Path;

use crate::kokoro::repo_files;

const MAX_WORD_LEN: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Strip,
    Keep,
}

#[derive(Default)]
pub(crate) struct StrayTokens {
    entries: HashMap<String, Decision>,
}

impl StrayTokens {
    pub(crate) fn load(repo: &Path) -> Self {
        let path = repo_files::STRAY_TOKENS.path(repo);
        match std::fs::read_to_string(&path) {
            Ok(content) => Self::parse(&content),
            Err(error) => {
                if error.kind() != ErrorKind::NotFound {
                    tracing::warn!(path = %path.display(), %error, "could not read stray-token list");
                }
                Self::default()
            }
        }
    }

    fn parse(content: &str) -> Self {
        let mut entries = HashMap::new();
        for (index, line) in content.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let entry = line.split_once(':').and_then(|(action, word)| {
                let decision = match action {
                    "strip" => Decision::Strip,
                    "keep" => Decision::Keep,
                    _ => return None,
                };
                let word = word.trim();
                valid_word(word).then(|| (word.to_ascii_lowercase(), decision))
            });
            if let Some((word, decision)) = entry {
                entries.insert(word, decision);
            } else {
                tracing::warn!(line = index + 1, "invalid stray-token list entry");
            }
        }
        Self { entries }
    }

    pub(crate) fn decision(&self, word: &str) -> Option<Decision> {
        if word.bytes().any(|b| b.is_ascii_uppercase()) {
            // Candidate words are at most 24 ASCII bytes. Fold into a stack
            // buffer so even an unmatched capitalized word needs no allocation.
            let mut buf = [0; MAX_WORD_LEN];
            let bytes = buf.get_mut(..word.len())?;
            bytes.copy_from_slice(word.as_bytes());
            bytes.make_ascii_lowercase();
            self.entries.get(std::str::from_utf8(bytes).ok()?).copied()
        } else {
            self.entries.get(word).copied()
        }
    }

    pub(crate) fn strip<'a>(&self, text: &'a str) -> (Cow<'a, str>, usize) {
        self.strip_from(text, false)
    }

    pub(crate) fn strip_in_place(&self, text: &mut String) -> usize {
        let (filtered, removed) = self.strip(text);
        if let Cow::Owned(filtered) = filtered {
            *text = filtered;
        }
        removed
    }

    pub(crate) fn strip_from<'a>(&self, text: &'a str, in_code: bool) -> (Cow<'a, str>, usize) {
        if !self.entries.values().any(|d| *d == Decision::Strip) {
            return (Cow::Borrowed(text), 0);
        }

        let mut filtered = String::new();
        let mut copied_through = 0;
        let mut removed = 0;
        for_each_candidate(text, in_code, |range, word| {
            if self.decision(word) == Some(Decision::Strip) {
                if removed == 0 {
                    filtered.reserve(text.len());
                }
                filtered.push_str(&text[copied_through..range.start]);
                copied_through = range.end;
                removed += 1;
            }
        });
        if removed == 0 {
            (Cow::Borrowed(text), 0)
        } else {
            filtered.push_str(&text[copied_through..]);
            (Cow::Owned(filtered), removed)
        }
    }
}

fn valid_word(word: &str) -> bool {
    (2..=MAX_WORD_LEN).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_alphabetic())
}

/// Carry the fence state across message boundaries in a single stream.
pub(crate) fn code_fence_state(text: &str, in_code: bool) -> bool {
    in_code ^ (text.match_indices("```").count() % 2 != 0)
}

/// Visit each matching ASCII word and the byte range of that word plus its
/// trailing ASCII spaces. The range never includes indentation or punctuation.
pub(crate) fn for_each_candidate<'a>(
    text: &'a str,
    mut in_code: bool,
    mut visit: impl FnMut(Range<usize>, &'a str),
) {
    let mut offset = 0;
    for part in text.split_inclusive(['\n', '。', '！', '？']) {
        if !in_code {
            let trimmed = part.trim_start();
            let word_len = trimmed.bytes().take_while(u8::is_ascii_alphabetic).count();
            let word = &trimmed[..word_len];
            let rest = &trimmed[word_len..];
            let following = rest.trim_start_matches(' ');
            if valid_word(word) && following.chars().next().is_some_and(is_cjk) {
                let start = offset + part.len() - trimmed.len();
                let end = start + word_len + rest.len() - following.len();
                visit(start..end, word);
            }
        }
        in_code = code_fence_state(part, in_code);
        offset += part.len();
    }
}

fn is_cjk(c: char) -> bool {
    matches!(
        c,
        // CJK punctuation, kana, and kana extensions.
        '\u{3001}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}' | '\u{1aff0}'..='\u{1b16f}'
        // CJK unified and compatibility ideographs and their extensions.
        | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}'
        | '\u{20000}'..='\u{2a6df}' | '\u{2a700}'..='\u{2ee5f}' | '\u{2f800}'..='\u{2fa1f}'
        | '\u{30000}'..='\u{323af}'
        // CJK compatibility punctuation, fullwidth forms, and halfwidth kana.
        | '\u{fe30}'..='\u{fe4f}' | '\u{ff01}'..='\u{ff60}' | '\u{ff66}'..='\u{ff9f}'
        | '\u{ffe0}'..='\u{ffe6}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stray_token_sentence_starts_and_ascii_case() {
        let list = StrayTokens::parse("strip: count\n");
        for (raw, expected) in [
            ("count 查狀態", "查狀態"),
            ("上去就成。count 先建好", "上去就成。先建好"),
            ("前文！ count 先查？\tCOUNT 問下去", "前文！ 先查？\t問下去"),
            ("前文\r\n\u{3000} \tCount   查", "前文\r\n\u{3000} \t查"),
            (
                " countかな。COUNTカナ。count，標點。countＡ",
                " かな。カナ。，標點。Ａ",
            ),
            ("count。", "。"),
        ] {
            let (filtered, count) = list.strip(raw);
            assert_eq!(filtered, expected, "{raw:?}");
            assert!(count > 0, "{raw:?}");
        }
    }

    #[test]
    fn stray_token_nonmatches_borrow_the_original_bytes() {
        let list = StrayTokens::parse("strip: count\nkeep: name\n");
        for raw in [
            "這個 count 很怪",
            "count the rows",
            "count 10",
            "count\t查",
            "count\u{3000}查",
            "count",
            "C 查",
            "counter 查",
            "name 名稱",
            "前文. count 查",
            "前文! count 查",
            "count#查",
            "前文\n```text\ncount 查。count 回\n```",
            "```\ncount 查",
        ] {
            let (filtered, count) = list.strip(raw);
            assert!(
                matches!(filtered, Cow::Borrowed(s) if s.as_ptr() == raw.as_ptr()),
                "{raw:?}"
            );
            assert_eq!(count, 0, "{raw:?}");
        }
    }

    #[test]
    fn stray_token_matches_respect_fences_and_word_lengths_for_detection_and_removal() {
        let raw = "count 查。```\ncount 保留。```\nCOUNT 回。abcdefghijklmnopqrstuvwx 好。abcdefghijklmnopqrstuvwxy 長。a 短";
        let mut words = Vec::new();
        for_each_candidate(raw, false, |_, word| words.push(word));
        assert_eq!(words, ["count", "COUNT", "abcdefghijklmnopqrstuvwx"]);
        let list = StrayTokens::parse("strip: count\nstrip: abcdefghijklmnopqrstuvwx\n");
        assert_eq!(
            list.strip(raw),
            (
                Cow::Owned(
                    "查。```\ncount 保留。```\n回。好。abcdefghijklmnopqrstuvwxy 長。a 短"
                        .to_string()
                ),
                3
            ),
        );
    }

    #[test]
    fn stray_token_list_parsing_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let list = StrayTokens::load(dir.path());
        assert_eq!(list.decision("count"), None);
        assert!(matches!(list.strip("count 查"), (Cow::Borrowed(_), 0)));
        assert!(repo_files::ALL.contains(&repo_files::STRAY_TOKENS));
        assert_eq!(repo_files::STRAY_TOKENS.keep, repo_files::Keep::ForAgent);
        let path = repo_files::STRAY_TOKENS.path(dir.path());
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            " # strip: ignored\n\nstrip: Count \r\nkeep: Rust\ninvalid\nother: what\nstrip: a\nstrip: bad-word\nstrip: good words\n",
        ).unwrap();
        let list = StrayTokens::load(dir.path());
        assert_eq!(list.decision("CoUnT"), Some(Decision::Strip));
        assert_eq!(list.decision("rust"), Some(Decision::Keep));
        assert_eq!(list.entries.len(), 2);
    }
}
