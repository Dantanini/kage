use std::path::Path;

use tracing::warn;
use teloxide::prelude::*;

pub const MAX_NOTIFY_CHARS: usize = 1500;

/// Split a startup notice into Telegram-sized messages.
///
/// One message when it already fits — byte-for-byte what it used to send;
/// otherwise numbered pieces, see [`crate::bot::tg_sender::split_numbered`].
pub fn split_notice(text: &str) -> Vec<String> {
    crate::bot::tg_sender::split_numbered(text, MAX_NOTIFY_CHARS)
}

/// Read the version stored from the previous boot.
pub fn read_last_version(data_dir: &Path) -> Option<String> {
    std::fs::read_to_string(data_dir.join(".last_version"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Persist the current version so the next boot can detect upgrades.
pub fn write_last_version(data_dir: &Path, version: &str) {
    if let Err(e) = std::fs::write(data_dir.join(".last_version"), version) {
        warn!("startup_notify: failed to write .last_version: {e}");
    }
}

/// Parse CHANGELOG.md and return the combined notes for all versions
/// strictly after `from_version` up to and including `to_version`.
/// Returns `None` when the changelog is empty or no matching entries found.
///
/// Expected format:
/// ```text
/// ## v0.0.2 - the sample date
/// - 修改 A
/// - 修改 B
///
/// ## v0.0.1 - the sample date
/// - 初始版本
/// ```
pub fn parse_changelog_between(
    changelog: &str,
    from_version: &str, // exclusive lower bound
    to_version: &str,   // inclusive upper bound
) -> Option<String> {
    let mut sections: Vec<((u64, u64, u64), Vec<String>)> = Vec::new();
    let mut in_range = false;
    let mut current_header: Option<String> = None;
    let mut current_version: (u64, u64, u64) = (0, 0, 0);
    let mut current_body: Vec<String> = Vec::new();

    let flush = |header: &Option<String>,
                 version: (u64, u64, u64),
                 body: &Vec<String>,
                 out: &mut Vec<((u64, u64, u64), Vec<String>)>| {
        if let Some(h) = header {
            if !body.is_empty() {
                let mut block = vec![h.clone()];
                block.extend(body.iter().cloned());
                block.push(String::new());
                out.push((version, block));
            }
        }
    };

    for line in changelog.lines() {
        if line.starts_with("## v") || line.starts_with("## V") {
            // Flush previous section if it was in range
            if in_range {
                flush(&current_header, current_version, &current_body, &mut sections);
            }

            let version = line
                .trim_start_matches('#')
                .trim()
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_start_matches('v')
                .trim_start_matches('V');

            let at_or_below_to = version_lte(version, to_version.trim_start_matches('v'));
            let above_from = !version_lte(version, from_version.trim_start_matches('v'));

            in_range = at_or_below_to && above_from;
            current_header = if in_range { Some(line.to_string()) } else { None };
            current_version = triple(version);
            current_body = Vec::new();
        } else if in_range {
            current_body.push(line.to_string());
        }
    }

    // Flush the last section
    if in_range {
        flush(&current_header, current_version, &current_body, &mut sections);
    }

    // Oldest first, by number. A union merge can leave the file in any
    // order; the notice must not inherit that.
    sections.sort_by_key(|(v, _)| *v);
    let mut result: Vec<String> = sections.into_iter().flat_map(|(_, b)| b).collect();

    // Trim trailing blank lines
    while result.last().map(|l: &String| l.is_empty()).unwrap_or(false) {
        result.pop();
    }

    if result.is_empty() {
        None
    } else {
        Some(result.join("\n"))
    }
}

pub fn fragment_version(file_name: &str) -> Option<(u64, u64, u64)> {
    let rest = file_name.strip_prefix('v')?.strip_suffix(".md")?;
    let (ver, slug) = rest.split_once('-')?;
    let slug_ok = !slug.is_empty()
        && !slug.starts_with('-')
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !slug_ok {
        return None;
    }
    let mut it = ver.split('.');
    let a = it.next()?.parse().ok()?;
    let b = it.next()?.parse().ok()?;
    let c = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some((a, b, c))
}

/// Every changelog entry the repo at `repo` knows about: `CHANGELOG.md`
/// followed by each `changelog.d/` fragment (by name), as one text in the
/// format [`parse_changelog_between`] reads. Order does not matter — that
/// parser picks and sorts by version. `None` when there is neither.
pub fn load_changelog(repo: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Ok(text) = std::fs::read_to_string(repo.join("CHANGELOG.md")) {
        parts.push(text);
    }
    let mut names: Vec<std::path::PathBuf> = std::fs::read_dir(repo.join("changelog.d"))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| fragment_version(&e.file_name().to_string_lossy()).is_some())
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    for p in names {
        match std::fs::read_to_string(&p) {
            Ok(text) => parts.push(text),
            Err(e) => warn!("startup_notify: cannot read {}: {e}", p.display()),
        }
    }
    if parts.is_empty() {
        return None;
    }
    // A fragment without a trailing newline must not glue its last line onto
    // the next fragment's heading.
    Some(
        parts
            .iter()
            .map(|t| t.trim_end_matches('\n'))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Parse a bare semver string into a comparable triple.
///
/// Shared by the range filter and the sort, so "which entries" and "in what
/// order" can never disagree about what a version is.
fn triple(s: &str) -> (u64, u64, u64) {
    let mut p = s
        .trim_start_matches('v')
        .trim_start_matches('V')
        .split('.')
        .map(|x| x.parse::<u64>().unwrap_or(0));
    (
        p.next().unwrap_or(0),
        p.next().unwrap_or(0),
        p.next().unwrap_or(0),
    )
}

/// Compare two bare semver strings (no "v" prefix). Returns true if `a <= b`.
/// Falls back to lexicographic comparison on parse failure.
fn version_lte(a: &str, b: &str) -> bool {
    fn parse(s: &str) -> (u64, u64, u64) {
        let mut parts = s.splitn(3, '.');
        let major = parts.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        let minor = parts.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        let patch = parts.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        (major, minor, patch)
    }
    parse(a) <= parse(b)
}

/// Build the startup notification message.
///
/// - Same version or first boot: "重啟成功，版本 v0.0.1"
/// - Version upgraded + changelog found: show changelog between versions
/// - Version upgraded but no changelog: show upgrade notice only
pub fn build_message(
    current_version: &str,
    last_version: Option<&str>,
    changelog_notes: Option<&str>,
) -> String {
    let v = format!("v{}", current_version.trim_start_matches('v'));

    match last_version {
        None => {
            // First boot: show notes if available, otherwise plain restart message
            if let Some(notes) = changelog_notes.filter(|n| !n.trim().is_empty()) {
                format!("🚀 kage {v} 啟動\n\n{notes}")
            } else {
                format!("✅ kage 重啟成功\n版本：{v}")
            }
        }
        Some(last) => {
            let last_bare = last.trim_start_matches('v');
            let cur_bare = current_version.trim_start_matches('v');
            if version_lte(cur_bare, last_bare) {
                // Same version or downgrade: plain restart
                format!("✅ kage 重啟成功\n版本：{v}")
            } else {
                // Upgrade
                let from_v = format!("v{}", last_bare);
                let mut msg = format!("🚀 kage 升級\n{from_v} → {v}");
                if let Some(notes) = changelog_notes.filter(|n| !n.trim().is_empty()) {
                    msg.push_str("\n\n");
                    msg.push_str(notes);
                }
                msg
            }
        }
    }
}

/// Send the startup notification directly via the Bot API.
/// Non-fatal: any error is warn-logged so the daemon still starts.
pub async fn send(
    bot: &crate::bot::outbound::Tg,
    chat_id: i64,
    thread_id: i64,
    text: &str,
) {
    let chunks = split_notice(text);
    let total = chunks.len();
    for (idx, chunk) in chunks.iter().enumerate() {
        // Small gap between messages so TG doesn't flood-control the burst.
        // Deliberately NOT the 5-second pause the reply path uses: `send` is
        // awaited during boot, and stalling startup for seconds to deliver a
        // notice is the wrong trade.
        if idx > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        }
        let request = bot
            .send(teloxide::types::ChatId(chat_id), chunk)
            .message_thread_id(thread_id as i32);
        match request.await {
            Ok(_) => {}
            Err(e) => warn!(
                "startup_notify: sendMessage error (chunk {}/{}): {e}",
                idx + 1,
                total
            ),
        }
    }
}

/// One attempt at posting a short notice in a topic: a single request, with
/// no waiting out a rate limit, no retry and nothing queued. `true` when
/// Telegram took it. For a caller that decides itself whether to try again.
pub async fn send_once(
    bot: &crate::bot::outbound::Tg,
    chat_id: i64,
    thread_id: i64,
    text: &str,
) -> bool {
    let chat = teloxide::types::ChatId(chat_id);
    let request = bot.send(chat, text).message_thread_id(thread_id as i32);
    match request.await {
        Ok(_) => true,
        Err(e) => {
            warn!("startup_notify: notice not sent this time: {e}");
            false
        }
    }
}

/// The forum thread the startup notification goes to: the thread of the agent
/// named `main_agent`, or `None` when no loaded agent has that name.
pub fn main_agent_thread(agents: &[crate::agents::LoadedAgent], main_agent: &str) -> Option<i64> {
    agents
        .iter()
        .find(|a| a.handle.name == main_agent)
        .map(|a| a.thread_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent_with_thread(name: &str, thread_id: i64) -> crate::agents::LoadedAgent {
        crate::agents::LoadedAgent {
            handle: crate::agents::AgentHandle {
                name: name.into(),
                repo_path: std::path::PathBuf::from("/nonexistent"),
            },
            boundary: crate::config::BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id,
        }
    }

    #[test]
    fn the_notice_goes_to_the_thread_of_the_configured_main_agent() {
        let agents = vec![agent_with_thread("Kitchen", 11), agent_with_thread("Hub", 22)];
        assert_eq!(main_agent_thread(&agents, "Hub"), Some(22));
        assert_eq!(main_agent_thread(&agents, "Garden"), None);
    }

    // ── split_notice ──────────────────────────────────────────────────────────

    #[test]
    fn a_short_notice_is_left_exactly_as_it_was() {
        // The common case (same-version restart) must not gain a counter or
        // change in any way.
        let msg = "✅ kage 重啟成功\n版本：v0.0.39";
        assert_eq!(split_notice(msg), vec![msg.to_string()]);
    }

    #[test]
    fn a_notice_at_the_limit_still_goes_as_one_message() {
        let msg = "字".repeat(MAX_NOTIFY_CHARS);
        assert_eq!(split_notice(&msg).len(), 1, "exactly at the cap must not split");
    }

    #[test]
    fn an_over_long_notice_splits_and_every_piece_respects_the_cap() {
        let msg = "這是一段升級說明。\n\n".repeat(400);
        let parts = split_notice(&msg);
        assert!(parts.len() > 1, "must split");
        for (i, p) in parts.iter().enumerate() {
            assert!(
                p.chars().count() <= MAX_NOTIFY_CHARS,
                "piece {} is {} chars, over the {} cap",
                i + 1,
                p.chars().count(),
                MAX_NOTIFY_CHARS
            );
        }
    }

    #[test]
    fn split_pieces_are_numbered_so_the_reader_knows_more_is_coming() {
        let msg = "升級說明一行。\n".repeat(500);
        let parts = split_notice(&msg);
        let n = parts.len();
        assert!(n > 1);
        for (i, p) in parts.iter().enumerate() {
            assert!(
                p.starts_with(&format!("({}/{})\n", i + 1, n)),
                "piece {} must start with its counter, got: {:?}",
                i + 1,
                p.chars().take(12).collect::<String>()
            );
        }
    }

    #[test]
    fn splitting_loses_no_content() {
        // Reassembling the bodies (counters stripped) must reproduce the input.
        let msg = "第一段內容\n\n第二段內容\n\n".repeat(200);
        let parts = split_notice(&msg);
        let rebuilt: String = parts
            .iter()
            .map(|p| p.split_once('\n').expect("counter line").1)
            .collect();
        assert_eq!(rebuilt, msg, "no characters may be dropped in the split");
    }

    // ── build_message ─────────────────────────────────────────────────────────

    #[test]
    fn first_boot_no_notes_shows_restart_success() {
        let msg = build_message("0.0.1", None, None);
        assert!(msg.contains("重啟成功"));
        assert!(msg.contains("v0.0.1"));
        assert!(!msg.contains("升級"));
    }

    #[test]
    fn first_boot_with_notes_shows_notes() {
        let notes = "## v0.0.1 - 2026-06-26\n- 初始版本";
        let msg = build_message("0.0.1", None, Some(notes));
        assert!(msg.contains("v0.0.1"));
        assert!(msg.contains("初始版本"));
        assert!(!msg.contains("重啟成功"));
    }

    #[test]
    fn same_version_shows_restart_success() {
        let msg = build_message("0.0.1", Some("0.0.1"), None);
        assert!(msg.contains("重啟成功"));
        assert!(!msg.contains("升級"));
    }

    #[test]
    fn upgrade_shows_upgrade_message() {
        let msg = build_message("0.0.2", Some("0.0.1"), None);
        assert!(msg.contains("升級"));
        assert!(msg.contains("v0.0.2"));
        assert!(msg.contains("0.0.1"));
    }

    #[test]
    fn upgrade_with_notes_shows_notes() {
        let notes = "## v0.0.2 - 2026-06-27\n- 修改 A";
        let msg = build_message("0.0.2", Some("0.0.1"), Some(notes));
        assert!(msg.contains("升級"));
        assert!(msg.contains("修改 A"));
    }

    #[test]
    fn version_with_v_prefix_normalized() {
        let msg = build_message("v0.0.1", Some("v0.0.1"), None);
        assert!(msg.contains("重啟成功"));
    }

    // ── parse_changelog_between ───────────────────────────────────────────────

    const SAMPLE: &str = "\
# Changelog

## v0.0.3 - 2026-06-28
- 功能 C

## v0.0.2 - 2026-06-27
- 功能 B

## v0.0.1 - 2026-06-26
- 功能 A
";

    #[test]
    fn changelog_single_version_range() {
        let notes = parse_changelog_between(SAMPLE, "0.0.1", "0.0.2").unwrap();
        assert!(notes.contains("功能 B"));
        assert!(!notes.contains("功能 A")); // from_version excluded
        assert!(!notes.contains("功能 C")); // above to_version
    }

    #[test]
    fn changelog_multi_version_range() {
        let notes = parse_changelog_between(SAMPLE, "0.0.1", "0.0.3").unwrap();
        assert!(notes.contains("功能 B"));
        assert!(notes.contains("功能 C"));
        assert!(!notes.contains("功能 A"));
    }

    #[test]
    fn changelog_no_match_returns_none() {
        let notes = parse_changelog_between(SAMPLE, "0.0.2", "0.0.2");
        assert!(notes.is_none()); // same version, no entries between
    }

    #[test]
    fn changelog_first_boot_from_zero() {
        let notes = parse_changelog_between(SAMPLE, "0.0.0", "0.0.1").unwrap();
        assert!(notes.contains("功能 A"));
    }

    // ── version_lte ───────────────────────────────────────────────────────────

    #[test]
    fn version_ordering() {
        assert!(version_lte("0.0.1", "0.0.1"));
        assert!(version_lte("0.0.1", "0.0.2"));
        assert!(version_lte("0.0.9", "0.1.0"));
        assert!(!version_lte("0.1.0", "0.0.9"));
        assert!(version_lte("1.2.3", "2.0.0"));
    }

    /// 同樣兩段 entry，順序顛倒，挑出來的內容必須一樣。
    ///
    /// 這條紅了就表示 `parse_changelog_between` 開始依賴排序了，
    /// 「往檔案尾巴加」那個約定也就不再安全。
    #[test]
    fn which_entries_get_picked_does_not_depend_on_their_order() {
        let newest_first = "\
## v0.0.3 - 2026-09-03
- 三
## v0.0.2 - 2026-09-02
- 二
## v0.0.1 - 2026-09-01
- 一
";
        let oldest_first = "\
## v0.0.1 - 2026-09-01
- 一
## v0.0.2 - 2026-09-02
- 二
## v0.0.3 - 2026-09-03
- 三
";
        for (label, text) in [("新在上", newest_first), ("舊在上", oldest_first)] {
            let picked = parse_changelog_between(text, "0.0.1", "0.0.3")
                .unwrap_or_else(|| panic!("{label}：什麼都沒挑到"));
            assert!(picked.contains("- 二"), "{label}：漏了 v0.0.2");
            assert!(picked.contains("- 三"), "{label}：漏了 v0.0.3");
            assert!(
                !picked.contains("- 一"),
                "{label}：v0.0.1 是排除的下界，不該被挑到"
            );
        }
    }

    /// 真正的那份 CHANGELOG 裡，版號不可以重複。
    ///
    /// 取代了「必須遞增」那一條。順序已經不重要了：CHANGELOG 走 union 合併，
    /// 兩支 PR 同時往檔尾加時兩段都會留下、但先後不定，而版號閘門取的是
    /// 最大值、重啟通知按版號挑也按版號排——**沒有任何地方再看位置**。
    ///
    /// 重複才是 union 合併真正會造成的傷害：兩支 PR 都挑了同一個版號，
    /// 合併後兩段共存，重啟通知會把同一版印兩次，而且閘門看不出來。
    #[test]
    fn no_version_appears_twice_in_the_real_changelog() {
        let text = include_str!("../CHANGELOG.md");
        let mut seen: Vec<&str> = Vec::new();
        for line in text.lines() {
            let Some(rest) = line.strip_prefix("## v") else {
                continue;
            };
            let ver = rest.split_whitespace().next().unwrap_or("");
            assert!(
                !seen.contains(&ver),
                "CHANGELOG 有兩段都叫 v{ver}。union 合併會讓兩支挑了同版號的 PR \
                 各留一段，重啟通知會把同一版印兩次——把其中一段改成下一個版號"
            );
            seen.push(ver);
        }
        assert!(seen.len() > 1, "CHANGELOG 裡找不到版本標題，解析壞了");
    }

    /// 通知的內容按版號排，不按它在檔案裡的位置排。
    #[test]
    fn the_notice_is_ordered_by_version_not_by_file_position() {
        // 故意把檔案寫成亂序，模擬 union 合併之後的樣子。
        let jumbled = "\
## v0.0.3 - c
- three
## v0.0.1 - a
- one
## v0.0.2 - b
- two
";
        let picked = parse_changelog_between(jumbled, "0.0.0", "0.0.3").expect("挑不到東西");
        let order: Vec<&str> = picked
            .lines()
            .filter(|l| l.starts_with("## v"))
            .map(|l| l.trim_start_matches("## v").split_whitespace().next().unwrap())
            .collect();
        assert_eq!(
            order,
            vec!["0.0.1", "0.0.2", "0.0.3"],
            "通知沿用了檔案順序；union 合併之後那個順序是隨機的"
        );
    }



    fn write(dir: &std::path::Path, rel: &str, text: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn load_changelog_merges_fragments_into_the_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        write(d, "CHANGELOG.md", "# Changelog\n\n## v0.0.1 - a\n- 一\n## v0.0.2 - b\n- 二\n");
        write(d, "changelog.d/v0.0.4-later.md", "## v0.0.4 - d\n- 四\n");
        write(d, "changelog.d/v0.0.3-thing.md", "## v0.0.3 - c\n- 三");
        write(d, "changelog.d/README.md", "- 這不是條目\n");
        write(d, "changelog.d/notes.txt", "## v0.0.9 - x\n- 不該出現\n");
        let text = load_changelog(d).expect("有 CHANGELOG 與碎片");
        let picked = parse_changelog_between(&text, "0.0.1", "0.0.4").expect("挑得到");
        for want in ["- 二", "- 三", "- 四"] {
            assert!(picked.contains(want), "漏了 {want}：{picked}");
        }
        assert!(!picked.contains("這不是條目"), "README 被當成條目");
        assert!(!picked.contains("不該出現"), "非碎片檔名被讀進來");
        let (p3, p4) = (picked.find("- 三").unwrap(), picked.find("- 四").unwrap());
        assert!(p3 < p4, "通知要按版號排");
    }

    #[test]
    fn load_changelog_reads_fragments_even_without_changelog_md() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "changelog.d/v0.0.3-thing.md", "## v0.0.3 - c\n- 三\n");
        let text = load_changelog(tmp.path()).expect("只有碎片也要讀");
        assert!(parse_changelog_between(&text, "0.0.2", "0.0.3").unwrap().contains("- 三"));
        let empty = tempfile::tempdir().unwrap();
        assert!(load_changelog(empty.path()).is_none());
    }

    #[test]
    fn fragment_version_parses_only_well_formed_names() {
        assert_eq!(fragment_version("v0.0.171-version-fragments.md"), Some((0, 0, 171)));
        assert_eq!(fragment_version("v1.2.3-a.md"), Some((1, 2, 3)));
        for bad in [
            "README.md",
            "0.0.1-x.md",
            "v0.0.1.md",
            "v0.0.1-.md",
            "v0.0.1-X.md",
            "v0.0.1-x.txt",
            "v0.0-x.md",
            "v0.0.1 x.md",
            "v0.0.1-x y.md",
        ] {
            assert_eq!(fragment_version(bad), None, "{bad} 不是碎片");
        }
    }

    #[test]
    fn startup_notice_call_site_reads_fragments() {
        let src = include_str!("main.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        let prod: String = prod
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let call = format!("{}::{}(", "startup_notify", "load_changelog");
        assert!(prod.contains(&call), "main.rs 的重啟通知沒有用 load_changelog");
        let direct = format!("join(\"{}\")", "CHANGELOG.md");
        assert!(!prod.contains(&direct), "main.rs 又直接只讀 CHANGELOG.md，碎片會被漏掉");
    }
}
