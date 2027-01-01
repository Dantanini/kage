//! Markdown into paragraphs: the one split the nightly tidy count and the
//! memory search share.
//!
//! A blank line, a heading or the start of a list item ends the paragraph
//! before it; list markers are dropped; runs of whitespace become one space.
//! A passage is identified by the SHA-256 of that normalised text, so files
//! keyed by passage (enrichment written by an earlier run, for instance) only
//! stay usable while this split does not change.

/// One paragraph of a Markdown text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paragraph {
    /// 1-based line the paragraph starts on.
    pub line: usize,
    /// Normalised text.
    pub text: String,
    /// The paragraph is a heading line.
    pub heading: bool,
}

/// The text after a list marker (`-`, `*`, `+`, `1.`, `1)`), or `None` when
/// `line` (already trimmed) does not start a list item.
fn list_item_body(line: &str) -> Option<&str> {
    let rest = match line.strip_prefix(['-', '*', '+']) {
        Some(rest) => rest,
        None => {
            let digits = line.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None;
            }
            line[digits..].strip_prefix(['.', ')'])?
        }
    };
    rest.starts_with(char::is_whitespace).then(|| rest.trim_start())
}

/// Paragraphs of a Markdown text with the line each starts on.
pub fn numbered_paragraphs(text: &str) -> Vec<Paragraph> {
    fn close(current: &mut String, start: usize, heading: bool, out: &mut Vec<Paragraph>) {
        if !current.is_empty() {
            out.push(Paragraph { line: start, text: std::mem::take(current), heading });
        }
    }
    let mut out = Vec::new();
    let mut current = String::new();
    let mut start = 0;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            close(&mut current, start, false, &mut out);
            continue;
        }
        let heading = line.starts_with('#');
        let item = list_item_body(line);
        if heading || item.is_some() {
            close(&mut current, start, false, &mut out);
        }
        for word in item.unwrap_or(line).split_whitespace() {
            if current.is_empty() {
                start = index + 1;
            } else {
                current.push(' ');
            }
            current.push_str(word);
        }
        if heading {
            close(&mut current, start, true, &mut out);
        }
    }
    close(&mut current, start, false, &mut out);
    out
}

/// Paragraphs of a Markdown text, normalised for comparison.
pub fn paragraphs(text: &str) -> Vec<String> {
    numbered_paragraphs(text).into_iter().map(|p| p.text).collect()
}

/// Lower-case hex SHA-256 of `text`: the stable id of a passage.
pub fn passage_id(text: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest.as_ref() {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_lines_headings_and_list_items_each_end_a_paragraph() {
        let text = "# Title\nfirst line\nsecond line\n\n- item one\n  continued\n- item two\n3) numbered\nplain\n";
        let got = numbered_paragraphs(text);
        let flat: Vec<(usize, &str, bool)> = got.iter().map(|p| (p.line, p.text.as_str(), p.heading)).collect();
        assert_eq!(
            flat,
            vec![
                (1, "# Title", true),
                (2, "first line second line", false),
                (5, "item one continued", false),
                (7, "item two", false),
                (8, "numbered plain", false),
            ]
        );
    }

    #[test]
    fn whitespace_runs_collapse_and_markers_without_a_space_stay() {
        assert_eq!(paragraphs("a \t b\u{3000}c\n-not an item\n"), vec!["a b c -not an item"]);
        assert_eq!(paragraphs("12.5 is a number\n"), vec!["12.5 is a number"]);
    }

    #[test]
    fn the_passage_id_is_the_sha256_of_the_text() {
        assert_eq!(
            passage_id("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
