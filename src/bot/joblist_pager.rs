
use teloxide::types::InlineKeyboardButton;

/// One outgoing message: its text and the inline-keyboard rows to attach.
pub type JoblistPage = (String, Vec<Vec<InlineKeyboardButton>>);

/// Headroom reserved on every page for the continuation marker line the
/// pager prepends to pages 2..N. Keeping it inside the budget up front means
/// adding the marker afterwards can never push a page over the limit.
const PAGE_MARKER_HEADROOM: usize = 48;

/// Pack `entries` (one per job: rendered text block + that job's button rows)
/// into pages of at most `limit` chars. The first page starts with `header`;
/// continuation pages are stamped `（第 i/N 頁）`. A single entry longer than
/// the per-page budget is truncated (with `…`) rather than dropped, so a
/// pathological description can no longer knock out the whole list.
pub fn paginate_joblist(header: &str, entries: Vec<JoblistPage>, limit: usize) -> Vec<JoblistPage> {
    let budget = limit.saturating_sub(PAGE_MARKER_HEADROOM).max(64);

    let mut pages: Vec<JoblistPage> = Vec::new();
    let mut text = String::from(header);
    let mut buttons: Vec<Vec<InlineKeyboardButton>> = Vec::new();

    for (entry_text, entry_rows) in entries {
        let entry_text = truncate_entry(entry_text, budget);
        // Would this entry push the current page over budget? Close the page
        // and start a fresh one — never split one job's block across pages.
        if !text.is_empty() && text.chars().count() + entry_text.chars().count() > budget {
            pages.push((std::mem::take(&mut text), std::mem::take(&mut buttons)));
        }
        text.push_str(&entry_text);
        buttons.extend(entry_rows);
    }
    if !text.is_empty() || pages.is_empty() {
        pages.push((text, buttons));
    }

    // Stamp continuation pages so a phone reader knows more arrived above.
    let total = pages.len();
    if total > 1 {
        for (i, (text, _)) in pages.iter_mut().enumerate().skip(1) {
            *text = format!("📋（第 {}/{total} 頁）\n{text}", i + 1);
        }
    }
    pages
}

/// The "✖ 關閉" row that sits at the bottom of every `/joblist` message.
pub fn close_row() -> Vec<InlineKeyboardButton> {
    vec![InlineKeyboardButton::callback(
        "✖ 關閉",
        crate::bot::admin::JobCloseCallback::to_data(),
    )]
}

/// Add [`close_row`] under each page's own buttons, so every message of a
/// multi-page list can be closed on its own.
pub fn with_close_row(pages: Vec<JoblistPage>) -> Vec<JoblistPage> {
    pages
        .into_iter()
        .map(|(text, mut rows)| {
            rows.push(close_row());
            (text, rows)
        })
        .collect()
}

/// Truncate one job's block to the per-page budget, preserving char (not
/// byte) boundaries so multi-byte Chinese text can't be cut mid-codepoint.
fn truncate_entry(entry: String, budget: usize) -> String {
    if entry.chars().count() <= budget {
        return entry;
    }
    let keep = budget.saturating_sub(2);
    let mut out: String = entry.chars().take(keep).collect();
    out.push_str("…\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn btn(tag: &str) -> Vec<Vec<InlineKeyboardButton>> {
        vec![vec![InlineKeyboardButton::callback(
            tag.to_string(),
            tag.to_string(),
        )]]
    }

    fn entry(tag: &str, len: usize) -> JoblistPage {
        let mut text = format!("\n{tag} ");
        while text.chars().count() < len {
            text.push('x');
        }
        text.push('\n');
        (text, btn(tag))
    }

    #[test]
    fn all_fits_on_a_single_page() {
        let pages = paginate_joblist(
            "📋 排程清單（2 個）\n",
            vec![entry("a", 100), entry("b", 100)],
            3600,
        );
        assert_eq!(pages.len(), 1);
        let (text, buttons) = &pages[0];
        assert!(text.starts_with("📋 排程清單"));
        assert!(text.contains("\na ") && text.contains("\nb "));
        assert_eq!(buttons.len(), 2, "both jobs' button rows on the one page");
        assert!(!text.contains("頁）"), "single page needs no continuation marker");
    }

    #[test]
    fn overflow_splits_into_pages_under_limit_in_order() {
        let entries: Vec<JoblistPage> = (0..24).map(|i| entry(&format!("job{i:02}"), 400)).collect();
        let pages = paginate_joblist("📋 排程清單（24 個）\n", entries, 3600);
        assert!(pages.len() > 1, "24×400 chars cannot fit one 3600-char page");
        for (text, _) in &pages {
            assert!(
                text.chars().count() <= 3600,
                "a page exceeded the TG budget: {} chars",
                text.chars().count()
            );
        }
        // Order preserved across pages; every job present exactly once.
        let joined: String = pages.iter().map(|(t, _)| t.as_str()).collect();
        let mut last = None;
        for i in 0..24 {
            let tag = format!("job{i:02}");
            let pos = joined.find(&tag).unwrap_or_else(|| panic!("{tag} missing"));
            assert!(last.is_none_or(|p| pos > p), "{tag} out of order");
            last = Some(pos);
        }
        // Buttons stay on the page that shows their job.
        for (text, buttons) in &pages {
            for row in buttons {
                let tag = &row[0].text;
                assert!(
                    text.contains(tag.as_str()),
                    "button {tag} landed on a page that does not show its job"
                );
            }
        }
    }

    #[test]
    fn continuation_pages_are_numbered() {
        let entries: Vec<JoblistPage> = (0..10).map(|i| entry(&format!("j{i}"), 900)).collect();
        let pages = paginate_joblist("📋 排程清單（10 個）\n", entries, 3600);
        assert!(pages.len() >= 3);
        let total = pages.len();
        for (i, (text, _)) in pages.iter().enumerate().skip(1) {
            let marker = format!("（第 {}/{total} 頁）", i + 1);
            assert!(
                text.starts_with(&format!("📋{marker}")),
                "page {} missing marker {marker}: {}",
                i + 1,
                &text[..text.len().min(40)]
            );
        }
        assert!(!pages[0].0.contains("頁）"), "first page keeps the plain header");
    }

    #[test]
    fn oversized_single_entry_is_truncated_not_fatal() {
        let huge = entry("monster", 9000);
        let pages = paginate_joblist("📋 排程清單（1 個）\n", vec![huge], 3600);
        for (text, _) in &pages {
            assert!(text.chars().count() <= 3600);
        }
        let joined: String = pages.iter().map(|(t, _)| t.as_str()).collect();
        assert!(joined.contains("monster"));
        assert!(joined.contains('…'), "truncation must be visible, not silent");
    }

    #[test]
    fn no_entries_still_returns_the_header_page() {
        let pages = paginate_joblist("📋 排程清單（0 個）\n", vec![], 3600);
        assert_eq!(pages.len(), 1);
        assert!(pages[0].0.starts_with("📋"));
        assert!(pages[0].1.is_empty());
    }

    fn is_close_row(row: &[InlineKeyboardButton]) -> bool {
        use teloxide::types::InlineKeyboardButtonKind::CallbackData;
        matches!(row, [b] if b.text == "✖ 關閉"
            && matches!(&b.kind, CallbackData(d)
                if crate::bot::admin::JobCloseCallback::from_data(d)
                    == Some(crate::bot::admin::JobCloseCallback::Close)))
    }

    #[test]
    fn close_row_is_one_close_button() {
        assert!(is_close_row(&close_row()));
    }

    #[test]
    fn every_page_ends_with_the_close_row_and_keeps_its_own_buttons() {
        let entries: Vec<JoblistPage> = (0..10).map(|i| entry(&format!("j{i}"), 900)).collect();
        let pages = paginate_joblist("📋 排程清單（10 個）\n", entries, 3600);
        assert!(pages.len() >= 3, "needs several pages to mean anything");
        let before: Vec<Vec<String>> = pages
            .iter()
            .map(|(_, rows)| rows.iter().map(|r| r[0].text.clone()).collect())
            .collect();
        let closed = with_close_row(pages);
        for (i, (_, rows)) in closed.iter().enumerate() {
            assert!(is_close_row(rows.last().expect("a page with no rows")), "page {} has no ✖ 關閉 at the bottom", i + 1);
            assert_eq!(rows.iter().filter(|r| is_close_row(r)).count(), 1, "page {} has it once", i + 1);
            let kept: Vec<String> = rows[..rows.len() - 1].iter().map(|r| r[0].text.clone()).collect();
            assert_eq!(kept, before[i], "page {} lost or reordered its own buttons", i + 1);
        }
    }

    #[test]
    fn a_page_without_buttons_still_gets_the_close_row() {
        let pages = with_close_row(vec![("read-only text".to_string(), Vec::new())]);
        assert_eq!(pages[0].0, "read-only text", "text untouched");
        assert_eq!(pages[0].1.len(), 1);
        assert!(is_close_row(&pages[0].1[0]));
    }

    #[test]
    fn joblist_handler_actually_uses_pager_and_dirty_banner() {
        let src = include_str!("teloxide_runner.rs");
        let handler = src
            .split("async fn handle_joblist_command")
            .nth(1)
            .expect("handle_joblist_command must exist");
        let handler = &handler[..handler.find("\nasync fn ").unwrap_or(handler.len())];
        assert!(
            handler.contains("paginate_joblist("),
            "/joblist handler must render through the pager — a single send loses the whole list at >4096 chars"
        );
        assert!(
            handler.contains("is_disk_dirty()"),
            "/joblist handler must surface the hand-edited-but-not-reloaded warning"
        );
    }

    #[test]
    fn joblist_handler_hides_fired_jobs_and_offers_the_done_button() {
        let src = include_str!("teloxide_runner.rs");
        let handler = src
            .split("async fn handle_joblist_command")
            .nth(1)
            .expect("handle_joblist_command must exist");
        let handler = &handler[..handler.find("\nasync fn ").unwrap_or(handler.len())];
        let hide = format!("fired_at.{}()", "is_none");
        assert!(
            handler.contains(&hide),
            "/joblist must filter fired one-offs out of the default view"
        );
        let button = format!("JobDoneListCallback::{}(", "to_data");
        assert!(
            handler.contains(&button),
            "/joblist must offer the 📁 已完成 button so the hidden records stay one tap away"
        );
    }

    #[test]
    fn joblist_handler_renders_through_the_view_and_hides_paused_jobs() {
        let src = include_str!("teloxide_runner.rs");
        let handler = src
            .split("async fn handle_joblist_command")
            .nth(1)
            .expect("handle_joblist_command must exist");
        let handler = &handler[..handler.find("\nasync fn ").unwrap_or(handler.len())];
        for (needle, why) in [
            (format!("joblist_view::{}(", "render_job_block"), "every job must go through the shared block renderer"),
            (format!("joblist_view::{}(", "upcoming_strip"), "the 24-hour strip is the first thing he reads"),
            (format!(".filter(|j| j.{})", "enabled"), "paused jobs must not sit in the default list"),
            (format!("JobPausedListCallback::{}(", "to_data"), "the ⏸ button keeps paused jobs one tap away"),
        ] {
            assert!(handler.contains(&needle), "{why}");
        }
    }

    /// The ⏸ list and its ▶ 啟用 button are only useful if the dispatcher
    /// routes them.
    #[test]
    fn callback_dispatcher_routes_paused_list_and_enable_buttons() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        for needle in [
            format!("JobPausedListCallback::{}(data)", "from_data"),
            format!("JobEnableCallback::{}(data)", "from_data"),
        ] {
            assert!(body.contains(&needle), "callback handler must dispatch {needle}");
        }
    }

    /// The button is only useful if the callback dispatcher routes it.
    #[test]
    fn callback_dispatcher_routes_the_done_list_button() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let needle = format!("JobDoneListCallback::{}(data)", "from_data");
        assert!(
            body.contains(&needle),
            "callback handler must dispatch the 📁 已完成 button (jdl)"
        );
    }

    #[test]
    fn joblist_opens_on_counts_and_each_category_is_one_button_away() {
        let src = include_str!("teloxide_runner.rs");
        let prod: String = src[..src.find("\n#[cfg(test)]").unwrap_or(src.len())]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let fn_body = |sig: &str| -> String {
            let f = &prod[prod.find(sig).unwrap_or_else(|| panic!("{sig} missing"))..];
            f[..f[1..].find("\n}\n").map(|i| i + 1).unwrap_or(f.len())].to_string()
        };
        let handler = fn_body("async fn handle_joblist_command(");
        for needle in [
            format!("joblist_view::{}(", "summary_lines"),
            format!("JobCategoryCallback::{}(cat)", "to_data"),
            format!("calendar::{}(now, 7)", "planned_notices"),
        ] {
            assert!(handler.contains(&needle), "owner opening view lacks {needle}");
        }
        // The whole list is the family member's view only: rendered once, in
        // a branch that returns before the owner's summary is built.
        let entries_call = format!("{}(", "job_list_entries");
        assert_eq!(handler.matches(&entries_call).count(), 1, "one list render in the handler");
        let list_at = handler.find(&entries_call).unwrap();
        let summary_at = handler.find(&format!("{}(", "summary_lines")).unwrap();
        assert!(list_at < summary_at, "the family list comes before the owner's summary");
        assert!(
            handler[list_at..summary_at].contains("return;"),
            "the owner's opening view must not render the whole list"
        );
        let branch = handler[..list_at].rfind("if ").expect("the list sits in a branch");
        assert!(
            handler[branch..].starts_with("if !caller_is_owner {"),
            "only a non-owner gets the whole list up front"
        );
        let cat = fn_body("async fn send_job_category(");
        for needle in [
            format!("cat.{}(j)", "includes"),
            format!("j.fired_at.{}()", "is_none"),
            format!("{}(services, &guard, &jobs, scope_agent.is_none(), true", "job_list_entries"),
            format!("{}(", "paginate_joblist"),
            format!("joblist_view::{}(&items", "render_planned"),
        ] {
            assert!(cat.contains(&needle), "category list lacks {needle}");
        }
        let entries = fn_body("fn job_list_entries(");
        assert!(entries.contains(&format!("joblist_view::{}(", "render_job_block")));
        assert!(prod.contains(&format!("JobCategoryCallback::{}(data)", "from_data")), "button not routed");
    }
}
