//! Inject only once, before the first dispatch via the common pipeline.
use super::{AuditEvent, AuditSink, EventType, LoadedAgent, Path};
use crate::memsearch::{
    recall::{self, Audience},
    search::Request,
    store::TURN_HEADER_OPEN,
};
use serde_json::json;
use std::time::{Duration, Instant};

fn question(raw: &str) -> String {
    let raw = raw
        .strip_prefix(TURN_HEADER_OPEN)
        .and_then(|rest| rest.split_once("\n\n"))
        .map_or(raw, |(_, s)| s);
    let numbered = raw.starts_with("【這是 ")
        && raw
            .lines()
            .next()
            .is_some_and(|line| line.ends_with("則訊息合併的一次提問】"));
    let queued = raw.starts_with("使用者在你處理上一則時連續傳了以下幾則訊息。");
    let mut words = Vec::new();
    for line in raw.lines().skip(usize::from(numbered || queued)) {
        let mut line = line.trim();
        if (line.starts_with("[有 ") && line.ends_with("個附件下載失敗，沒有收到檔案。]"))
            || (numbered && line == "(附件)")
            || (queued && line.starts_with("【第 ") && line.ends_with("】"))
        {
            continue;
        }
        if numbered
            && line.starts_with('[')
            && let Some((_, part)) = line.split_once("] ")
        {
            line = part.split_once("  ").map_or("", |(_, s)| s);
        }
        if let Some((_, rest)) = crate::bot::effort::EffortLevel::parse_prefix(line) {
            line = rest.trim()
        }
        if line.starts_with('/') && line.split_whitespace().count() == 1 {
            continue;
        }
        if !line.is_empty() {
            words.push(line)
        }
    }
    // Bound the length before allocating the token counts for every location.
    words.join(" ").chars().take(384).collect()
}

pub(super) async fn hint(
    target: &LoadedAgent,
    role: &str,
    raw: &str,
    data: &Path,
    shared: bool,
    identified: bool,
    audit: &dyn AuditSink,
) -> String {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let question = question(raw);
    if question.is_empty() {
        return String::new();
    }
    let then = Instant::now();
    let repo = target.handle.repo_path.clone();
    let data = data.to_owned();
    let reader = role.to_owned();
    let trace = crate::trace::current()
        .filter(|_| identified)
        .map(|i| i.to_string())
        .unwrap_or_default();
    let others = if shared {
        target.boundary.allowed_roles.clone()
    } else {
        vec![]
    };
    let run = async {
        let permit = SLOTS.acquire().await.map_err(|_| "busy")?;
        tokio::task::spawn_blocking(move || {
            // Keep the slot until the scan stops, even if the turn was cancelled.
            let _permit = permit;
            let request = Request {
                question,
                ..Default::default()
            };
            recall::lookup(
                &repo,
                Some(&data),
                &request,
                Audience::Turn {
                    role: &reader,
                    trace: &trace,
                    shared: &others,
                },
                None,
            )
            .map_err(|_| "scan_failed")
        })
        .await
        .map_err(|_| "worker_failed")?
    };
    let outcome = tokio::time::timeout(Duration::from_secs(15), run)
        .await
        .unwrap_or(Err("lookup_timeout"));
    let (hint, status, hits, vectors, paired, works) = match outcome {
        Ok(r) => (
            r.prompt(),
            r.status,
            r.hits.len(),
            r.vectors,
            r.paired,
            r.hits.iter().filter(|h| h.rel.starts_with("works/")).count(),
        ),
        Err(reason) => (
            format!("\n【自動檢索失敗 · {reason}】未確認有無來源。\n"),
            reason.into(),
            0,
            0,
            0,
            0,
        ),
    };
    let _ = audit.append(&AuditEvent {
        ts: chrono::Utc::now(),
        event_type: EventType::ToolCall,
        agent: Some(target.handle.name.clone()),
        source_role: Some(role.into()),
        data: json!({"kind":"memory_recall","path":status,"hits":hits,"works":works,"vectors":vectors,
                    "paired":paired,"elapsed_ms":then.elapsed().as_millis()}),
    });
    hint
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn automatic_recall_strips_time_effort_merged_labels_and_attachment_notices() {
        let raw = "【現在時間】2031-01-02\n\n【這是 2 則訊息合併的一次提問】\n\n[1] 09:42  /L5 test query\n      (附件)\n[2] 09:43  last\n\n[有 1 個附件下載失敗，沒有收到檔案。]";
        assert_eq!(question(raw), "test query last");
        assert_eq!(
            question(
                "使用者在你處理上一則時連續傳了以下幾則訊息。\n\n【第 1 則 · 01:02:03】\nfirst\n\n【第 2 則 · 01:02:04】\nsecond"
            ),
            "first second"
        );
    }
}
