
use std::path::Path;

use serde_json::Value;
use tracing::{info, warn};

use crate::bot::dispatcher::{AgentDispatcher, DispatchError};
use crate::bot::rolling_summary::{read_rolling_summary, write_rolling_summary};

/// How many recent turns stay in L0 (prepended verbatim). Older turns
/// are eligible for L0.5 compression. Matches `L0_RECENT_TURNS` in
/// `pipeline.rs` so we don't double-cover the same window.
pub const L0_WINDOW: usize = 10;

/// Soft byte budget for the regenerated summary — matches the read-side
/// budget in `rolling_summary.rs`. The model is asked to stay under
/// this; the read path will truncate if it doesn't.
pub const TARGET_BYTES: usize = 2_048;

/// Build the Mem0-style consolidation prompt. Chinese-first because
/// every kage agent's audience operates in 繁體中文 — keeping the
/// internal consolidator prompt in the same language avoids drift
/// between input log entries (zh) and instructions (en).
///
/// `older_turns` should be JSON values shaped like
/// `{"ts":"…","role":"user|agent","text":"…"}` (the on-disk format from
/// [`pipeline::append_conversation_turn`]). The prompt formats them
/// inline; missing fields fall back to `?`.
pub fn build_mem0_prompt(
    agent_name: &str,
    existing_summary: Option<&str>,
    older_turns: &[Value],
) -> String {
    let mut s = String::with_capacity(4_096);
    s.push_str(&format!(
        "你是 agent {:?} 的記憶整合員（consolidator）。\n\
         任務：把舊的對話 log 壓縮成 ≤ {} bytes 的滾動摘要。\n\n",
        agent_name, TARGET_BYTES
    ));

    s.push_str("== 既有滾動摘要 ==\n");
    match existing_summary {
        Some(es) if !es.trim().is_empty() => {
            s.push_str(es.trim());
            s.push('\n');
        }
        _ => s.push_str("（尚無，從零開始建立）\n"),
    }
    s.push('\n');

    s.push_str("== 新對話（要納入） ==\n");
    if older_turns.is_empty() {
        s.push_str("（沒有舊對話可整合，直接輸出既有摘要或空字串）\n");
    } else {
        for turn in older_turns {
            let ts = turn.get("ts").and_then(|v| v.as_str()).unwrap_or("?");
            let role = turn.get("role").and_then(|v| v.as_str()).unwrap_or("?");
            let text = turn.get("text").and_then(|v| v.as_str()).unwrap_or("");
            s.push_str(&format!("[{ts}] {role}: {text}\n"));
        }
    }
    s.push('\n');

    s.push_str(
        "== 整合規則（Mem0 風格） ==\n\
         針對對話中的每個獨立事實 / 事件 / 偏好，做以下 4 種判斷之一：\n\
         1. ADD — 全新資訊（既有摘要沒提）→ 寫進新摘要\n\
         2. UPDATE — 已知事項的後續變化 → 寫新版本、省略舊版\n\
         3. DELETE — 新對話跟既有摘要矛盾且新的對 → 不要寫進新摘要\n\
         4. NOOP — 純重複，沒新資訊 → 跳過\n\n",
    );

    let target_bytes = TARGET_BYTES;
    let target_chars = TARGET_BYTES / 3;
    s.push_str(&format!(
        "== 輸出規則 ==\n\
         直接輸出整合後的「滾動摘要」全文，**僅內容本身**，不要任何說明 / 前言 / markdown frontmatter。\n\
         - 中文敘述風格（不要 bullet list 太多，自然句子為主）\n\
         - 保留時間性（誰在什麼時間說了 / 做了什麼）\n\
         - 把對話脈絡保留下來，不只是 fact dump\n\
         - 整體 ≤ {target_bytes} bytes（中文約 {target_chars} 字元上限）\n\
         - 如果整合後沒任何內容（純 NOOP）→ 輸出既有摘要原文 / 空字串\n\n\
         現在開始：\n"
    ));

    s
}

/// Clean a consolidator reply by stripping common conversational
/// preambles the model insists on emitting despite the "no preamble"
/// instruction. Best-effort — anything we don't recognize passes
/// through. The read path budget cap will still catch outliers.
pub fn clean_consolidator_reply(reply: &str) -> String {
    let mut text = reply.trim().to_string();

    // Strip ```...``` fences (the model sometimes wraps the summary in
    // a code block even though we asked for plain text).
    if let Some(stripped) = text.strip_prefix("```") {
        if let Some(end) = stripped.find("```") {
            let inner = &stripped[..end];
            // Drop optional language tag on the first line.
            let first_newline = inner.find('\n').unwrap_or(0);
            text = inner[first_newline..].trim().to_string();
        }
    }

    // Strip a leading "新滾動摘要：" / "整合後摘要：" preamble line.
    for prefix in &[
        "新滾動摘要：",
        "新滾動摘要:",
        "整合後摘要：",
        "整合後摘要:",
        "新摘要：",
        "新摘要:",
        "滾動摘要：",
        "滾動摘要:",
    ] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest.trim().to_string();
            break;
        }
    }

    text
}

/// Run one regeneration pass for `agent`. Reads L0 source +
/// existing summary, asks `dispatcher` to compress, writes the
/// result. Best-effort — returns the error so the caller can log
/// without disrupting the main dispatch path.
///
/// `older_turns` is the slice the caller decided to consolidate
/// (typically everything in `conversation-log.jsonl` older than
/// the [`L0_WINDOW`] most recent entries). Passing it in (rather
/// than reading the log here) keeps the regen function pure and
/// trivially testable.
pub async fn regen_for_agent(
    agent: &crate::agents::LoadedAgent,
    source_role: &str,
    dispatcher: &dyn AgentDispatcher,
    older_turns: &[Value],
) -> Result<RegenOutcome, DispatchError> {
    if older_turns.is_empty() {
        return Ok(RegenOutcome::Skipped("no older turns to consolidate".into()));
    }

    let existing = read_rolling_summary(&agent.handle.repo_path);
    let prompt = build_mem0_prompt(&agent.handle.name, existing.as_deref(), older_turns);

    info!(
        target: "kage::rolling_summary",
        agent = %agent.handle.name,
        older_turns = older_turns.len(),
        existing_bytes = existing.as_ref().map(|s| s.len()).unwrap_or(0),
        "regen: dispatching consolidator"
    );

    let resp = dispatcher.dispatch(agent, source_role, &prompt).await?;
    let cleaned = clean_consolidator_reply(&resp.text);

    if cleaned.trim().is_empty() {
        warn!(
            target: "kage::rolling_summary",
            agent = %agent.handle.name,
            "regen: consolidator returned empty reply, keeping existing summary"
        );
        return Ok(RegenOutcome::EmptyReply);
    }

    if let Err(e) = write_rolling_summary(&agent.handle.repo_path, &cleaned) {
        warn!(
            target: "kage::rolling_summary",
            agent = %agent.handle.name,
            error = %e,
            "regen: write_rolling_summary failed"
        );
        return Ok(RegenOutcome::WriteFailed(e.to_string()));
    }

    info!(
        target: "kage::rolling_summary",
        agent = %agent.handle.name,
        new_bytes = cleaned.len(),
        "regen: wrote new rolling-summary.md"
    );
    Ok(RegenOutcome::Written {
        new_bytes: cleaned.len(),
    })
}

/// Outcome of a regen call. Read by the caller for telemetry / TG
/// admin replies. None of these are "errors" in the trait sense — a
/// regen never blocks a user-facing dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegenOutcome {
    /// New summary written. `new_bytes` is the cleaned length.
    Written {
        /// Byte count of the rewritten summary.
        new_bytes: usize,
    },
    /// Consolidator returned an empty reply — existing summary kept.
    EmptyReply,
    /// Disk write failed; existing summary kept.
    WriteFailed(String),
    /// No older turns to consolidate; skipped.
    Skipped(String),
}

/// Split a conversation log into (l0_recent, older_for_consolidation).
/// `l0_recent` is the last [`L0_WINDOW`] turns the dispatch prepends
/// verbatim; `older` is everything before that — input to
/// [`regen_for_agent`].
pub fn partition_log(turns: Vec<Value>) -> (Vec<Value>, Vec<Value>) {
    let total = turns.len();
    if total <= L0_WINDOW {
        return (turns, Vec::new());
    }
    let split = total - L0_WINDOW;
    let mut iter = turns.into_iter();
    let older: Vec<Value> = (&mut iter).take(split).collect();
    let recent: Vec<Value> = iter.collect();
    (recent, older)
}

/// Read every turn from `<agent_repo>/memory/conversation-log.jsonl`,
/// returning them oldest-first. Used by callers that want the full log
/// for partitioning into L0 vs older.
pub fn read_full_log(agent_repo: &Path) -> Vec<Value> {
    let path = crate::kokoro::repo_files::CONVERSATION_LOG.path(agent_repo);
    let Ok(content) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    content
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn turn(ts: &str, role: &str, text: &str) -> Value {
        json!({"ts": ts, "role": role, "text": text})
    }

    #[test]
    fn build_prompt_includes_agent_name_and_target_budget() {
        let p = build_mem0_prompt("學習", None, &[turn("t1", "user", "hi")]);
        assert!(p.contains("\"學習\""));
        assert!(p.contains(&TARGET_BYTES.to_string()));
        assert!(p.contains("Mem0 風格"));
        assert!(p.contains("ADD"));
        assert!(p.contains("UPDATE"));
        assert!(p.contains("DELETE"));
        assert!(p.contains("NOOP"));
    }

    #[test]
    fn build_prompt_marks_empty_existing_as_zero_start() {
        let p = build_mem0_prompt("a", None, &[turn("t1", "user", "hi")]);
        assert!(p.contains("尚無，從零開始建立"));
    }

    #[test]
    fn build_prompt_marks_blank_existing_as_zero_start() {
        let p = build_mem0_prompt("a", Some("   \n\t  "), &[turn("t1", "user", "hi")]);
        assert!(p.contains("尚無，從零開始建立"));
    }

    #[test]
    fn build_prompt_includes_existing_summary_content() {
        let p = build_mem0_prompt("a", Some("user asked about stock XYZ"), &[turn("t1", "user", "hi")]);
        assert!(p.contains("user asked about stock XYZ"));
    }

    #[test]
    fn build_prompt_formats_each_turn() {
        let turns = vec![
            turn("2026-05-18T01:00:00+08:00", "user", "你好"),
            turn("2026-05-18T01:00:05+08:00", "agent", "我在"),
        ];
        let p = build_mem0_prompt("a", None, &turns);
        assert!(p.contains("[2026-05-18T01:00:00+08:00] user: 你好"));
        assert!(p.contains("[2026-05-18T01:00:05+08:00] agent: 我在"));
    }

    #[test]
    fn build_prompt_handles_missing_fields() {
        let bad = json!({"text": "lonely"});
        let p = build_mem0_prompt("a", None, &[bad]);
        assert!(p.contains("[?] ?: lonely"));
    }

    #[test]
    fn build_prompt_signals_no_older_turns() {
        let p = build_mem0_prompt("a", Some("existing"), &[]);
        assert!(p.contains("沒有舊對話可整合"));
    }

    #[test]
    fn clean_strips_code_fence() {
        let raw = "```\nuser asked about stock XYZ\n```";
        assert_eq!(clean_consolidator_reply(raw), "user asked about stock XYZ");
    }

    #[test]
    fn clean_strips_code_fence_with_lang_tag() {
        let raw = "```markdown\nuser asked about stock XYZ\n```";
        assert_eq!(clean_consolidator_reply(raw), "user asked about stock XYZ");
    }

    #[test]
    fn clean_strips_preamble_labels() {
        let raw = "新滾動摘要：user asked about stock XYZ";
        assert_eq!(clean_consolidator_reply(raw), "user asked about stock XYZ");
    }

    #[test]
    fn clean_handles_pure_summary_passthrough() {
        let raw = "User asked today about stock XYZ; the reply was 73.80.";
        assert_eq!(clean_consolidator_reply(raw), raw);
    }

    #[test]
    fn clean_trims_outer_whitespace() {
        let raw = "\n\n  user asked about XYZ \n";
        assert_eq!(clean_consolidator_reply(raw), "user asked about XYZ");
    }

    #[test]
    fn partition_keeps_all_when_under_window() {
        let turns: Vec<Value> = (0..5).map(|i| turn(&format!("t{i}"), "user", "x")).collect();
        let (recent, older) = partition_log(turns.clone());
        assert_eq!(recent.len(), 5);
        assert!(older.is_empty());
    }

    #[test]
    fn partition_splits_correctly_when_over_window() {
        let turns: Vec<Value> = (0..15).map(|i| turn(&format!("t{i}"), "user", "x")).collect();
        let (recent, older) = partition_log(turns);
        assert_eq!(recent.len(), L0_WINDOW);
        assert_eq!(older.len(), 5);
        // Older are the FIRST entries, recent are the LAST.
        assert_eq!(older[0].get("ts").unwrap(), "t0");
        assert_eq!(recent[L0_WINDOW - 1].get("ts").unwrap(), "t14");
    }

    #[test]
    fn read_full_log_returns_empty_for_missing_file() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(read_full_log(dir.path()).is_empty());
    }

    #[test]
    fn read_full_log_parses_jsonl_in_order() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let path = dir.path().join("memory").join("conversation-log.jsonl");
        let body = r#"{"ts":"t1","role":"user","text":"a"}
{"ts":"t2","role":"agent","text":"b"}
"#;
        std::fs::write(&path, body).unwrap();
        let log = read_full_log(dir.path());
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].get("text").unwrap(), "a");
        assert_eq!(log[1].get("text").unwrap(), "b");
    }
}
