
/// Placeholder sentinel for extracted `<code>` spans during line rendering.
/// U+0001 cannot appear in agent output (control chars are stripped below),
/// so round-tripping through it is collision-free.
const SPAN_SENTINEL: char = '\u{1}';

/// Render escaped text to TG-safe HTML. Falls back to the input (already
/// safe: it is what kage sent for months) when the self-check fails.
pub fn render_markdown(escaped: &str) -> String {
    // Strip the sentinel defensively so agent text can never alias a span.
    let clean: String = escaped.chars().filter(|c| *c != SPAN_SENTINEL).collect();
    let rendered = render_blocks(&clean);
    if html_balanced(&rendered) {
        rendered
    } else {
        clean
    }
}

/// Block pass: fenced code first (its contents are opaque), then tables,
/// then per-line inline rendering.
fn render_blocks(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        if trimmed.starts_with("```") {
            // Find the closing fence. No closing fence → not a block; emit
            // the line verbatim and move on.
            if let Some(end_rel) = lines[i + 1..]
                .iter()
                .position(|l| l.trim_start().starts_with("```"))
            {
                let body = lines[i + 1..i + 1 + end_rel].join("\n");
                out.push(format!("<pre>{body}</pre>"));
                i += end_rel + 2;
                continue;
            }
            out.push(lines[i].to_string());
            i += 1;
            continue;
        }
        if let Some((consumed, mut flowed)) = try_table(&lines[i..]) {
            // Table rows re-flow into lines; those lines then get the normal
            // inline pass (cells routinely carry `**bold**`).
            for l in flowed.drain(..) {
                out.push(render_inline(&l));
            }
            i += consumed;
            continue;
        }
        out.push(render_line(lines[i]));
        i += 1;
    }
    out.join("\n")
}

/// Detect a markdown table starting at `lines[0]` and re-flow it.
///
/// Shape: a header row (`| a | b |`), a separator row (`|---|:--:|`), and at
/// least one data row. Returns `(lines consumed, replacement lines)`. Each
/// data row becomes a block — first cell bolded as the row's title line, the
/// remaining cells as `・header：cell` lines — because a phone screen fits
/// prose lines, never columns.
fn try_table(lines: &[&str]) -> Option<(usize, Vec<String>)> {
    fn is_row(l: &str) -> bool {
        let t = l.trim();
        t.starts_with('|') && t.len() > 1
    }
    fn is_separator(l: &str) -> bool {
        let t = l.trim();
        is_row(t) && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ')) && t.contains('-')
    }
    fn cells(l: &str) -> Vec<String> {
        let t = l.trim().trim_start_matches('|').trim_end_matches('|');
        t.split('|').map(|c| c.trim().to_string()).collect()
    }

    if lines.len() < 3 || !is_row(lines[0]) || !is_separator(lines[1]) || is_separator(lines[0]) {
        return None;
    }
    let mut consumed = 2;
    let mut rows: Vec<Vec<String>> = Vec::new();
    while consumed < lines.len() && is_row(lines[consumed]) && !is_separator(lines[consumed]) {
        rows.push(cells(lines[consumed]));
        consumed += 1;
    }
    if rows.is_empty() {
        return None;
    }
    let headers = cells(lines[0]);
    let mut out = Vec::new();
    for (ri, row) in rows.iter().enumerate() {
        if ri > 0 {
            out.push(String::new());
        }
        let title = row.first().cloned().unwrap_or_default();
        out.push(format!("▸ **{}**", strip_md_emphasis(&title)));
        for (ci, cell) in row.iter().enumerate().skip(1) {
            if cell.is_empty() {
                continue;
            }
            let label = headers
                .get(ci)
                .map(|h| strip_md_emphasis(h))
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| format!("欄{}", ci + 1));
            out.push(format!("・{label}：{cell}"));
        }
    }
    Some((consumed, out))
}

/// Remove `**` pairs without rendering them — used where the text is about to
/// be wrapped in `<b>` anyway (headings, table row titles); nesting `<b>`
/// inside `<b>` is a TG-parser gamble this module refuses to take.
fn strip_md_emphasis(s: &str) -> String {
    s.replace("**", "")
}

/// Per-line pass: headings, then inline spans.
fn render_line(line: &str) -> String {
    let t = line.trim_start();
    let hashes = t.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
        let body = t[hashes + 1..].trim();
        let inner = render_inline(&strip_md_emphasis(body));
        return format!("<b>{inner}</b>");
    }
    render_inline(line)
}

/// Inline spans: extract `code` spans to sentinels, render bold + links on
/// the rest, then splice the code spans back as `<code>`.
fn render_inline(line: &str) -> String {
    // 1. Extract `code` spans.
    let mut spans: Vec<String> = Vec::new();
    let mut buf = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(open) = rest.find('`') {
        if let Some(close_rel) = rest[open + 1..].find('`') {
            let inner = &rest[open + 1..open + 1 + close_rel];
            if inner.is_empty() {
                // `` — literal backticks, keep and move on.
                buf.push_str(&rest[..open + 2]);
            } else {
                buf.push_str(&rest[..open]);
                buf.push(SPAN_SENTINEL);
                buf.push_str(&spans.len().to_string());
                buf.push(SPAN_SENTINEL);
                spans.push(inner.to_string());
            }
            rest = &rest[open + 2 + close_rel..];
        } else {
            break;
        }
    }
    buf.push_str(rest);

    // 2. Bold + links on the code-free text.
    let mut s = render_bold(&buf);
    s = render_links(&s);

    // 3. Splice code spans back.
    for (i, span) in spans.iter().enumerate() {
        let needle = format!("{SPAN_SENTINEL}{i}{SPAN_SENTINEL}");
        s = s.replace(&needle, &format!("<code>{span}</code>"));
    }
    s
}

/// `**bold**` → `<b>bold</b>`, non-greedy pairs, unmatched `**` left alone.
fn render_bold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find("**") {
        let Some(close_rel) = rest[open + 2..].find("**") else {
            break;
        };
        let inner = &rest[open + 2..open + 2 + close_rel];
        if inner.trim().is_empty() {
            // `****` or `** **` — decoration, not emphasis. Emit literally.
            out.push_str(&rest[..open + 2]);
            rest = &rest[open + 2..];
            continue;
        }
        out.push_str(&rest[..open]);
        out.push_str("<b>");
        out.push_str(inner);
        out.push_str("</b>");
        rest = &rest[open + 4 + close_rel..];
    }
    out.push_str(rest);
    out
}

/// `[text](url)` → `<a href="url">text</a>` for http/https/tg URLs only.
/// Anything else (javascript:, relative paths, file paths in prose) passes
/// through untouched — a wrong link TG rejects would kill the whole message.
fn render_links(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('[') {
        let Some(mid_rel) = rest[open..].find("](") else {
            break;
        };
        let mid = open + mid_rel;
        let Some(close_rel) = rest[mid + 2..].find(')') else {
            break;
        };
        let text = &rest[open + 1..mid];
        let url = &rest[mid + 2..mid + 2 + close_rel];
        let scheme_ok = url.starts_with("http://")
            || url.starts_with("https://")
            || url.starts_with("tg://");
        if text.is_empty() || text.contains('[') || url.contains(char::is_whitespace) || !scheme_ok
        {
            out.push_str(&rest[..open + 1]);
            rest = &rest[open + 1..];
            continue;
        }
        out.push_str(&rest[..open]);
        out.push_str(&format!("<a href=\"{url}\">{text}</a>"));
        rest = &rest[mid + 2 + close_rel + 1..];
    }
    out.push_str(rest);
    out
}

/// Verify the rendered output only contains the tags this module (or the
/// mention expander) emits, properly nested, with no bare `<`. This is the
/// runtime gate that lets the renderer be wrong without the user ever
/// receiving a message TG rejects.
pub fn html_balanced(s: &str) -> bool {
    let known_open = ["b", "i", "u", "s", "code", "pre", "a"];
    let mut stack: Vec<&str> = Vec::new();
    let mut rest = s;
    while let Some(lt) = rest.find('<') {
        let tail = &rest[lt + 1..];
        if let Some(name) = tail.strip_prefix('/') {
            // Closing tag: must be a known name AND match the innermost open.
            let Some(gt) = name.find('>') else { return false };
            let tag = &name[..gt];
            let Some(expected) = known_open.iter().find(|k| **k == tag) else {
                return false;
            };
            if stack.pop() != Some(*expected) {
                return false;
            }
            rest = &name[gt + 1..];
            continue;
        }
        // Opening tag: `b>`-style or `a href="...">`.
        let Some(gt) = tail.find('>') else { return false };
        let inside = &tail[..gt];
        let tag_name = inside.split(' ').next().unwrap_or("");
        if !known_open.contains(&tag_name) {
            return false;
        }
        if tag_name == "a" {
            // Only the exact shape we emit: a href="..." with a quoted value
            // free of `<` and `"`-imbalance.
            let Some(href) = inside.strip_prefix("a href=\"") else {
                return false;
            };
            if !href.ends_with('"') || href[..href.len() - 1].contains(['"', '<']) {
                return false;
            }
        } else if inside != tag_name {
            // No attributes allowed on anything but <a>.
            return false;
        }
        stack.push(known_open[known_open.iter().position(|k| *k == tag_name).unwrap()]);
        rest = &tail[gt + 1..];
    }
    stack.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- inline -------------------------------------------------------------

    #[test]
    fn bold_pairs_become_b_tags() {
        assert_eq!(render_markdown("**粗體**可以"), "<b>粗體</b>可以");
        assert_eq!(render_markdown("a **b** c **d** e"), "a <b>b</b> c <b>d</b> e");
    }

    #[test]
    fn unmatched_bold_is_left_verbatim() {
        assert_eq!(render_markdown("2**3 是次方"), "2**3 是次方");
        assert_eq!(render_markdown("**沒關"), "**沒關");
    }

    #[test]
    fn inline_code_becomes_code_tag_and_shields_its_contents() {
        assert_eq!(
            render_markdown("跑 `cargo **test**` 即可"),
            "跑 <code>cargo **test**</code> 即可"
        );
    }

    #[test]
    fn heading_becomes_bold_line_without_hashes() {
        assert_eq!(render_markdown("## 標題 **重點**"), "<b>標題 重點</b>");
    }

    #[test]
    fn http_link_is_rendered_but_javascript_is_not() {
        assert_eq!(
            render_markdown("[說明](https://x.dev/a)"),
            "<a href=\"https://x.dev/a\">說明</a>"
        );
        let js = "[x](javascript:alert(1))";
        assert_eq!(render_markdown(js), js);
    }

    #[test]
    fn escaped_input_stays_escaped() {
        // finalize hands us pre-escaped text; the renderer must not unescape
        // or double-escape it.
        assert_eq!(render_markdown("a &lt;T&gt; &amp; b"), "a &lt;T&gt; &amp; b");
    }

    // --- blocks -------------------------------------------------------------

    #[test]
    fn fenced_block_becomes_pre_and_shields_everything() {
        let input = "前\n```rust\n**not bold**\n| a | b |\n```\n後";
        assert_eq!(
            render_markdown(input),
            "前\n<pre>**not bold**\n| a | b |</pre>\n後"
        );
    }

    #[test]
    fn unclosed_fence_is_left_verbatim() {
        let input = "```\n**x**";
        assert_eq!(render_markdown(input), "```\n<b>x</b>");
    }

    #[test]
    fn table_reflows_to_one_field_per_line() {
        let input = "| 項目 | 金額 | 備註 |\n|---|---|---|\n| 電費 | 1200 | 每月 |\n| 網路 | 800 | 年繳 |";
        let out = render_markdown(input);
        assert!(!out.contains('|'), "no raw pipes may survive: {out}");
        assert!(out.contains("▸ <b>電費</b>"), "row title bolded: {out}");
        assert!(out.contains("・金額：1200"), "cells become label：value lines: {out}");
        assert!(out.contains("・備註：每月"), "{out}");
        assert!(out.contains("▸ <b>網路</b>"), "every row re-flows: {out}");
        // Rows are separated by a blank line.
        assert!(out.contains("・備註：年繳"), "{out}");
    }

    #[test]
    fn header_and_separator_alone_are_not_a_table() {
        let input = "| a | b |\n|---|---|";
        assert_eq!(render_markdown(input), input);
    }

    #[test]
    fn pipe_prose_without_separator_is_not_a_table() {
        let input = "|這只是引用風格的行\n|第二行";
        assert_eq!(render_markdown(input), input);
    }

    // --- the runtime gate ----------------------------------------------------

    #[test]
    fn balanced_accepts_what_the_renderer_emits() {
        for case in [
            "<b>x</b> and <code>y</code>",
            "<pre>a\nb</pre>",
            "<a href=\"https://x.dev\">t</a>",
            "plain &lt;text&gt;",
        ] {
            assert!(html_balanced(case), "{case}");
        }
    }

    #[test]
    fn balanced_rejects_bare_lt_unknown_tags_and_bad_nesting() {
        for case in [
            "a < b",
            "<script>x</script>",
            "<b>x",
            "<b>x</code>",
            "<b onclick=\"x\">y</b>",
            "<a href=\"a\"b\">t</a>",
        ] {
            assert!(!html_balanced(case), "{case}");
        }
    }

    /// The gate must run INSIDE render_markdown — a renderer bug must fall
    /// back to the escaped input, never ship broken HTML. (Mutation target:
    /// deleting the check makes this red via the call-site assertion.)
    #[test]
    fn render_markdown_gates_its_own_output() {
        let src = include_str!("tg_render.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let f = body.find("pub fn render_markdown").expect("entry point");
        let f_body: String = body[f..].chars().take(600).collect();
        assert!(
            f_body.contains("html_balanced(&rendered)"),
            "the self-check must gate the rendered output:\n{f_body}"
        );
        assert!(
            f_body.contains("} else {"),
            "and there must be a fallback branch:\n{f_body}"
        );
    }

    #[test]
    fn mention_anchor_from_upstream_passes_through_balanced() {
        // finalize runs mentions BEFORE this renderer; its <a> output must
        // survive both the render pass and the gate.
        let input = "請 <a href=\"tg://user?id=42\">小藍</a> 看 **這個**";
        let out = render_markdown(input);
        assert_eq!(out, "請 <a href=\"tg://user?id=42\">小藍</a> 看 <b>這個</b>");
    }

    #[test]
    fn sentinel_chars_in_input_cannot_alias_code_spans() {
        let evil = format!("{SPAN_SENTINEL}0{SPAN_SENTINEL} `x`");
        assert_eq!(render_markdown(&evil), "0 <code>x</code>");
    }
}
