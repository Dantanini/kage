
/// agent 用來表示「這次沒事」的標記。
pub const MARKER: &str = "[KAGE_QUIET]";

/// 附在 cron 任務指示裡，告訴 agent 什麼時候用 [`MARKER`]。
pub const PROMPT_HINT: &str = "若這次沒有任何需要使用者知道、決定或處理的事（例如只是確認「進行中」「沒有變化」），\
回覆只寫單獨一行 [KAGE_QUIET]：kage 不會發到群組，brief 照寫。\
有結果、失敗、要他決定或要提醒的事，就正常回覆，不要用它。";

/// 拿掉獨立成行的 [`MARKER`]。共用的回覆處理器呼叫它，所以互動回合誤用也不會把語法
/// 印在畫面上。句子中間提到它是內容、不是指令，留著（同 `agent_reply` 其他標記的慣例）。
pub fn strip_marker(text: &str) -> String {
    if !text.contains(MARKER) {
        return text.to_string();
    }
    text.lines()
        .filter(|l| l.trim() != MARKER)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 標記處理完之後的回覆是不是「沒東西可送」：只剩 cron 標頭（`[cron · …]` 那行）、
/// `[KAGE_SPLIT]`、空白。
pub fn is_quiet(text: &str) -> bool {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let mut rest: Vec<&str> = Vec::new();
    if let Some(first) = lines.next() {
        if !is_cron_header(first) {
            rest.push(first);
        }
    }
    rest.extend(lines);
    rest.iter().all(|l| *l == "[KAGE_SPLIT]")
}

/// 去掉最前面 kage 加的 `[cron · …]` 標頭（流水帳另有 model 欄，不重複存）。沒有標頭就原樣。
pub fn strip_cron_header(text: &str) -> &str {
    let trimmed = text.trim_start_matches('\n');
    let (first, rest) = trimmed.split_once('\n').unwrap_or((trimmed, ""));
    if is_cron_header(first.trim()) {
        rest
    } else {
        text
    }
}

/// `[cron · …]`：kage 自己加在排程回覆最前面的那一行（模型、effort）。
fn is_cron_header(line: &str) -> bool {
    line.starts_with("[cron · ") && line.ends_with(']') && line.matches(']').count() == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAG: &str = "[cron · 總管#claude-opus-5-5/high/3]";

    #[test]
    fn marker_alone_after_strip_is_quiet() {
        let raw = format!("{TAG}\n{MARKER}\n");
        assert!(is_quiet(&strip_marker(&raw)));
    }

    #[test]
    fn strip_cron_header_drops_only_the_kage_header() {
        assert_eq!(strip_cron_header(&format!("{TAG}\n第 4 項完成")), "第 4 項完成");
        assert_eq!(strip_cron_header("沒有標頭\n第二行"), "沒有標頭\n第二行");
        assert_eq!(strip_cron_header("[cron · 是內容] 還有字"), "[cron · 是內容] 還有字");
        assert_eq!(strip_cron_header(TAG), "");
    }

    #[test]
    fn header_only_or_blank_is_quiet() {
        assert!(is_quiet(""));
        assert!(is_quiet("  \n\n"));
        assert!(is_quiet(&format!("{TAG}\n")));
        assert!(is_quiet(&format!("{TAG}\n\n   \n")));
        assert!(is_quiet(&format!("{TAG}\n[KAGE_SPLIT]\n\n")));
    }

    #[test]
    fn any_real_text_is_not_quiet() {
        assert!(!is_quiet("接力進行中"));
        assert!(!is_quiet(&format!("{TAG}\n第 2 項完成：#320")));
        // 標記旁邊有字：照送、只拿掉標記。
        let mixed = strip_marker(&format!("{TAG}\n{MARKER}\n排程失敗，請看一下"));
        assert!(!is_quiet(&mixed));
        assert!(!mixed.contains(MARKER), "標記不能留在要送出的文字裡");
        assert!(mixed.contains("排程失敗"));
    }

    #[test]
    fn a_line_that_merely_starts_like_the_header_is_text() {
        // 只有第一行、而且是完整的 [cron · …] 才算標頭；正文裡長得像的不吃掉。
        assert!(!is_quiet("[cron · 這不是標頭，是正文"));
        assert!(!is_quiet(&format!("{TAG}\n{TAG}")));
    }

    #[test]
    fn a_marker_named_mid_sentence_is_content() {
        let raw = format!("沒事就回 {MARKER} 這樣。");
        let s = strip_marker(&raw);
        assert_eq!(s, raw);
        assert!(!is_quiet(&s));
    }

    #[test]
    fn indented_marker_line_is_still_the_marker() {
        assert!(is_quiet(&strip_marker(&format!("{TAG}\n   {MARKER}  \n"))));
    }
}
