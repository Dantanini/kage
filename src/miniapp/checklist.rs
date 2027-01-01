//! A Markdown list file as a checklist the page can show.
//!
//! `## ` headings are sections; each top-level `- ` line under one is an
//! item, with any indented lines that follow it. Front matter, text outside
//! a section and items already ticked in the file (`- [x]`) are left out.
//!
//! An item's id is a hash of its section and text, so it stays the same
//! between reads while the line itself is unchanged, and a tick that arrives
//! after the line was edited or removed finds nothing instead of the wrong
//! item.

use serde::Serialize;

/// Most items shown across all sections.
pub(crate) const MAX_ITEMS: usize = 300;
/// Longest item text sent to the page, in characters.
pub(crate) const MAX_ITEM_CHARS: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Item {
    pub(crate) id: String,
    pub(crate) text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Section {
    pub(crate) title: String,
    pub(crate) items: Vec<Item>,
}

/// The sections of `markdown` to show. `wanted` empty = every section;
/// otherwise only sections with exactly those titles, in file order.
pub(crate) fn parse(markdown: &str, wanted: &[String]) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    let mut shown = false;
    let mut open_item = false;
    let mut total = 0usize;
    for line in body(markdown).lines() {
        if let Some(title) = line.strip_prefix("## ") {
            let title = title.trim();
            shown = wanted.is_empty() || wanted.iter().any(|w| w.trim() == title);
            open_item = false;
            if shown {
                sections.push(Section { title: title.to_string(), items: Vec::new() });
            }
            continue;
        }
        if line.starts_with('#') {
            // Another heading level ends the current section's list.
            open_item = false;
            if line.starts_with("# ") {
                shown = false;
            }
            continue;
        }
        if !shown {
            continue;
        }
        let Some(section) = sections.last_mut() else { continue };
        if let Some(rest) = line.strip_prefix("- ") {
            open_item = false;
            let rest = rest.trim();
            if rest.starts_with("[x] ") || rest.starts_with("[X] ") || rest == "[x]" || rest == "[X]" {
                continue;
            }
            let text = rest.strip_prefix("[ ] ").unwrap_or(rest).trim();
            if text.is_empty() || total >= MAX_ITEMS {
                continue;
            }
            total += 1;
            open_item = true;
            section.items.push(Item { id: String::new(), text: text.to_string() });
        } else if open_item && (line.starts_with(' ') || line.starts_with('\t')) && !line.trim().is_empty() {
            if let Some(item) = section.items.last_mut() {
                item.text.push('\n');
                item.text.push_str(line.trim());
            }
        } else {
            open_item = false;
        }
    }
    // Lines that read the same share a base id. Each is numbered within
    // the ones still open ("2of3"), so when one of them is done the others
    // get new ids instead of inheriting the id of the one that was sent.
    let mut copies: std::collections::HashMap<String, (usize, usize)> = std::collections::HashMap::new();
    for section in &sections {
        for item in &section.items {
            copies.entry(item_id(&section.title, &item.text)).or_default().1 += 1;
        }
    }
    for section in &mut sections {
        for item in &mut section.items {
            let base = item_id(&section.title, &item.text);
            let (nth, of) = copies.get_mut(&base).expect("counted above");
            *nth += 1;
            item.id = if *of == 1 { base } else { format!("{base}-{nth}of{of}") };
            if item.text.chars().count() > MAX_ITEM_CHARS {
                item.text = item.text.chars().take(MAX_ITEM_CHARS).collect::<String>() + "…";
            }
        }
    }
    sections
}

/// `markdown` without a leading `---` front matter block.
fn body(markdown: &str) -> &str {
    let Some(rest) = markdown.strip_prefix("---\n").or_else(|| markdown.strip_prefix("---\r\n")) else {
        return markdown;
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        offset += line.len();
        if line.trim_end() == "---" {
            return &rest[offset..];
        }
    }
    markdown
}

/// 16 hex characters of SHA-256 over the section title and the full text.
fn item_id(section: &str, text: &str) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(section.as_bytes());
    ctx.update(b"\n");
    ctx.update(text.as_bytes());
    ctx.finish().as_ref().iter().take(8).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "---\ntitle: list\n---\n\n# Open items\nintro line\n\n## Due\n- pay the bill\n- [ ] renew the pass\n  bring the old card\n- [x] already done\n\n## Notes\n- not a task\n\n## Decide\n- pick a colour\n\n### detail\n- nested heading item\n\n# Archive\n## Due\n- old thing\n";

    fn titles(sections: &[Section]) -> Vec<(&str, Vec<&str>)> {
        sections.iter().map(|s| (s.title.as_str(), s.items.iter().map(|i| i.text.as_str()).collect())).collect()
    }

    #[test]
    fn sections_and_items_come_out_in_file_order() {
        let all = parse(FILE, &[]);
        assert_eq!(
            titles(&all),
            vec![
                ("Due", vec!["pay the bill", "renew the pass\nbring the old card"]),
                ("Notes", vec!["not a task"]),
                ("Decide", vec!["pick a colour", "nested heading item"]),
                ("Due", vec!["old thing"]),
            ]
        );
    }

    #[test]
    fn only_the_wanted_sections_are_shown() {
        let wanted = vec!["Due".to_string(), "Decide".to_string()];
        let some = parse(FILE, &wanted);
        assert_eq!(some.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), vec!["Due", "Decide", "Due"]);
        assert!(some.iter().all(|s| s.title != "Notes"));
    }

    #[test]
    fn ticked_lines_and_front_matter_are_left_out() {
        let all = parse(FILE, &[]);
        let texts: Vec<&str> = all.iter().flat_map(|s| s.items.iter().map(|i| i.text.as_str())).collect();
        assert!(!texts.iter().any(|t| t.contains("already done")));
        assert!(!texts.iter().any(|t| t.contains("title: list")));
        assert!(!texts.iter().any(|t| t.contains("intro line")));
        // Front matter that happens to look like a section and an item.
        let front = parse("---\n## not a section\n- not an item\n---\n## A\n- real\n", &[]);
        assert_eq!(titles(&front), vec![("A", vec!["real"])]);
    }

    #[test]
    fn an_id_follows_the_text_not_the_position() {
        let before = parse("## A\n- one\n- two\n", &[]);
        let after = parse("## A\n- zero\n- two\n- one\n", &[]);
        let id = |sections: &[Section], text: &str| {
            sections[0].items.iter().find(|i| i.text == text).map(|i| i.id.clone()).unwrap()
        };
        assert_eq!(id(&before, "one"), id(&after, "one"));
        assert_eq!(id(&before, "two"), id(&after, "two"));
        assert_ne!(id(&before, "one"), id(&before, "two"));
        assert_eq!(id(&before, "one").len(), 16);
        let edited = parse("## A\n- one!\n", &[]);
        assert_ne!(id(&before, "one"), edited[0].items[0].id);
        let moved = parse("## B\n- one\n", &[]);
        assert_ne!(id(&before, "one"), moved[0].items[0].id, "the section is part of the id");
    }

    #[test]
    fn identical_lines_get_distinct_ids() {
        let twins = parse("## A\n- same\n- same\n- same\n", &[]);
        let ids: Vec<&str> = twins[0].items.iter().map(|i| i.id.as_str()).collect();
        let base = parse("## A\n- same\n", &[])[0].items[0].id.clone();
        assert_eq!(ids, vec![format!("{base}-1of3"), format!("{base}-2of3"), format!("{base}-3of3")]);
    }

    #[test]
    fn finishing_one_of_two_identical_lines_gives_the_other_a_new_id() {
        let both = parse("## A\n- same\n- same\n- other\n", &[]);
        let left = parse("## A\n- [x] same\n- same\n- other\n", &[]);
        let sent_before: Vec<&str> = both[0].items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(left[0].items.len(), 2);
        assert!(!sent_before[..2].contains(&left[0].items[0].id.as_str()), "the one left is not taken for either");
        assert_eq!(left[0].items[1].id, both[0].items[2].id, "other lines keep their ids");
    }

    #[test]
    fn long_lists_and_long_items_are_capped() {
        let many: String = std::iter::once("## A\n".to_string()).chain((0..MAX_ITEMS + 5).map(|i| format!("- item {i}\n"))).collect();
        assert_eq!(parse(&many, &[])[0].items.len(), MAX_ITEMS);
        let long = format!("## A\n- {}\n", "字".repeat(MAX_ITEM_CHARS + 10));
        let item = &parse(&long, &[])[0].items[0];
        assert_eq!(item.text.chars().count(), MAX_ITEM_CHARS + 1);
        assert!(item.text.ends_with('…'));
    }

    #[test]
    fn a_file_without_sections_shows_nothing() {
        assert!(parse("- loose item\n", &[]).is_empty());
        assert!(parse("", &[]).is_empty());
        assert!(parse("---\nunterminated front matter\n## A\n- x\n", &[]).len() == 1);
    }
}
