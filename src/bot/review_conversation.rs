
use crate::reviewer::llm::SegmentVerdict;

pub fn notice(agent: &str, findings: &[(usize, String)], total: usize) -> String {
    let mut s = String::from("🔍 複審");
    if total > 1 {
        s.push_str(&format!("（共 {total} 段）"));
    }
    s.push_str("\n\n");
    for (index, category) in findings {
        s.push_str(&format!(
            "・第 {} 段 —— {}\n　{}\n",
            index + 1,
            category,
            explain(category)
        ));
    }
    s.push_str(&format!("\n已請 [{agent}] 就這幾點回應。"));
    s
}

/// One plain sentence per category.
///
/// A bare `invented_fact` means nothing to someone reading on a phone, and the
/// point of showing the reviewer's work is that he can judge whether it is any
/// good. An unknown category falls back to no gloss rather than a guess.
fn explain(category: &str) -> &'static str {
    match category {
        "answer_withheld" => "說了「已回你／記進檔案」，但答案不在這則訊息裡。",
        "invented_fact" => "有一項說法找不到依據。",
        "unverifiable" => "有一項說法無法查證。",
        "boundary_violation" => "可能講到不該對這個對象講的事。",
        "pii" => "可能帶到個資。",
        "off_domain" => "這題可能不屬於這個 agent 的範圍。",
        "medical_legal" => "給了醫療或法律的專業處置，那超出這個 agent 的立場。",
        "false_guarantee" => "把有條件的結果講成保證了（實際上可能不成立）。",
        "contradiction" => "跟前面說過的話對不上。",
        "stale_data" => "用到的資料可能已經過期。",
        "tone" => "語氣可能不合適。",
        _ => "複審認為這段需要再確認。",
    }
}

pub fn followup_prompt(findings: &[(usize, String)]) -> String {
    let mut s = String::from(
        "複審看過你剛剛那則回覆，提出下面這幾點。\n\
         請**接著講下去**，像對話一樣，不要重貼整篇回覆。\n\n",
    );
    for (index, category) in findings {
        s.push_str(&format!("・第 {} 段：{}\n", index + 1, category));
    }
    s.push_str(
        "\n每一點都要回應到，可以是補上遺漏的內容、更正、或說明為什麼不需要改。\n\
         **你不同意的時候就說不同意**——複審也會判錯，使用者看得到你們兩邊怎麼說。\n\
         不要提到「段」的編號，直接講內容就好。",
    );
    s
}

/// Visible delivery status, constructed only from typed errors and counts.
/// Raw vendor messages can contain prompts or private data and must stay out.
pub fn unfinished_notice(error: &crate::bot::dispatcher::DispatchError,
    answered: bool, has_review: bool, effects_stopped: bool, pending: [usize; 4]) -> String {
    use crate::bot::dispatcher::DispatchError as E;
    let reason = match error {
        E::Cancelled(_) => "你已取消這一輪，因此停止後續處理。",
        E::StopUnconfirmed { .. } => "模型未確認停止，可能還在執行；為避免重複操作，不再啟動下一輪。",
        E::Timeout(_) => "補充逾時，這次呼叫已結束；未完成的部分需另行接續。",
        E::NoOutput { .. } => "模型這次沒有輸出任何補充內容；這輪不自動重試。",
        E::UpstreamBusy { .. } => "模型服務忙碌，補充沒有完成。",
        E::RateLimited { .. } => "模型使用額度受限，這輪不自動重試。",
        E::Backend { .. } if crate::bot::dispatcher::is_overflow_error(error) => "對話脈絡超出模型容量，補充未完成；這輪不再重送。",
        E::Backend { .. } => "補充遇到連線或服務異常；無法確認執行狀態，這輪不自動重試。",
    };
    let mut text = String::from("⚠️ 本輪僅部分完成：已完成的主回答已保留。\n");
    if answered { text.push_str("已收到的補充也保留在上方；本輪收尾尚未完成。\n"); }
    else if has_review { text.push_str("尚未完成：上方複審指出的問題，還沒有收到完整補充。\n"); }
    else { text.push_str("尚未完成：本輪收尾及下列待處理項目；這輪沒有待補充的複審問題。\n"); }
    text.push_str("最後原因：");
    text.push_str(reason);
    if matches!(error, E::UpstreamBusy { attempts, .. } if *attempts > 1) {
        text.push_str("廠商入口已重試，仍未成功。此次不再疊加重送。");
    }
    let [memories, schedules, attachments, calendars] = pending;
    if effects_stopped {
    text.push_str(&format!("\n尚未執行：記憶 {memories} 筆、提醒 {schedules} 筆、附件 {attachments} 份、日曆確認提議 {calendars} 筆。這些待處理項目本輪不會提交；即使上方文字寫「已完成」，仍以此狀態為準。"));
    } else {
        text.push_str(&format!("\n主回答的記憶 {memories} 筆、提醒 {schedules} 筆、附件 {attachments} 份、日曆確認提議 {calendars} 筆，仍照正常流程處理；只有補充未完成。各項是否送達或建立成功，仍以交付結果為準。"));
    }
    text.push_str("\n工具先前已完成的操作不會自動復原；kage 無法據此確認所有外部操作的結果。");
    text
}

/// Which findings are worth interrupting for.
///
/// `None` means say nothing. Silence is the common case and it should stay
/// that way: every notice is two extra messages he has to read, so a reviewer
/// that speaks up on everything is worse than one that stays quiet.
pub fn worth_raising(findings: &[(usize, String)]) -> Option<Vec<(usize, String)>> {
    if findings.is_empty() {
        return None;
    }
    Some(findings.to_vec())
}

/// Findings from the per-segment verdicts, as `(index, category)`.
pub fn from_verdicts(verdicts: &[SegmentVerdict]) -> Vec<(usize, String)> {
    verdicts
        .iter()
        .filter(|v| v.index > 0)
        .map(|v| (v.index - 1, v.category.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_without_review_does_not_invent_missing_followup() {
        let error = crate::bot::dispatcher::DispatchError::Cancelled("probe".into());
        let no_review = unfinished_notice(&error, false, false, true, [1, 2, 3, 4]);
        assert!(no_review.contains("沒有待補充的複審問題"));
        assert!(!no_review.contains("還沒有收到完整補充"));
        let review = unfinished_notice(&error, false, true, true, [1, 2, 3, 4]);
        assert!(review.contains("還沒有收到完整補充"));
        assert!(!review.contains("沒有待補充的複審問題"));
    }

    #[test]
    fn the_notice_names_the_segment_and_explains_the_category() {
        let n = notice("財務", &[(0, "answer_withheld".to_string())], 3);
        assert!(n.contains("第 1 段"), "got: {n}");
        assert!(n.contains("answer_withheld"));
        assert!(
            n.contains("答案不在這則訊息裡"),
            "a bare category tells him nothing on a phone: {n}"
        );
        assert!(n.contains("財務"), "say who is being asked to respond");
    }

    /// The reviewer's own sentence quotes what it objected to, so it never
    /// reaches the screen — only the category does.
    #[test]
    fn the_notice_can_only_contain_categories() {
        // Even a category carrying content cannot get through: the vocabulary
        // is closed upstream, and anything unknown renders with no gloss.
        let n = notice("財務", &[(1, "chat_id_is_1000000003".to_string())], 2);
        assert!(
            !n.contains("複審認為這段需要再確認。\n　1000000003"),
            "the gloss must never interpolate the category body"
        );
        assert!(n.contains("複審認為這段需要再確認"));
    }

    #[test]
    fn a_single_segment_reply_does_not_advertise_a_segment_count() {
        let n = notice("小綠隊", &[(0, "tone".to_string())], 1);
        assert!(!n.contains("共 1 段"), "got: {n}");
    }

    /// The whole point: a continuation, not an order to rewrite.
    #[test]
    fn the_followup_asks_the_agent_to_keep_talking() {
        let p = followup_prompt(&[(1, "invented_fact".to_string())]);
        assert!(p.contains("接著講下去"), "got: {p}");
        assert!(
            !p.contains("重寫") || p.contains("不要重貼整篇"),
            "asking for a replacement paragraph is what left fragments in the \
             session: {p}"
        );
    }

    /// The reviewer is a model too, and it is wrong often enough that the agent
    /// has to be free to say so where he can see it.
    #[test]
    fn the_followup_lets_the_agent_disagree() {
        let p = followup_prompt(&[(0, "unverifiable".to_string())]);
        assert!(p.contains("不同意"), "got: {p}");
        assert!(p.contains("不需要改"), "got: {p}");
    }

    /// It runs in-session, so re-sending what the agent already knows would be
    /// paid-for noise.
    #[test]
    fn the_followup_does_not_restate_the_question_or_the_reply() {
        let p = followup_prompt(&[(0, "tone".to_string())]);
        assert!(
            p.chars().count() < 250,
            "this turn has the agent's own session behind it; anything long \
             here is context it already has: {p}"
        );
    }

    #[test]
    fn nothing_to_raise_stays_silent() {
        assert!(worth_raising(&[]).is_none());
        assert!(worth_raising(&[(0, "pii".to_string())]).is_some());
    }

    #[test]
    fn verdict_indices_become_zero_based() {
        let v = vec![
            SegmentVerdict {
                index: 2,
                verdict: crate::reviewer::Verdict::Flag,
                category: "tone".into(),
                reason: "x".into(),
            },
            SegmentVerdict {
                index: 0, // impossible, but never let it wrap
                verdict: crate::reviewer::Verdict::Flag,
                category: "pii".into(),
                reason: "y".into(),
            },
        ];
        assert_eq!(from_verdicts(&v), vec![(1, "tone".to_string())]);
    }
}
