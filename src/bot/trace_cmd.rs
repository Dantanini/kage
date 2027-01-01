
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Utc};

use crate::audit::writer::{AuditEvent, AuditSink};
use crate::audit::EventType;
use crate::trace::TraceId;

/// `data.kind` of the audit event linking a turn to the messages it put on
/// screen.
pub const DELIVERED_KIND: &str = "delivered";

/// How many days of audit files a lookup reads (newest first). The journal
/// keeps about nine; two weeks covers that with room.
pub const AUDIT_DAYS: usize = 14;

/// Record which Telegram messages a turn put on screen.
///
/// `trace` is the turn's number when the caller runs outside the turn's task
/// (the TG runner); `None` stamps whatever number is current (the cron
/// sender runs inside `fire`'s scope). Nothing to record → nothing written.
pub fn record_delivery(
    audit: &dyn AuditSink,
    trace: Option<&TraceId>,
    agent: &str,
    chat_id: i64,
    message_ids: &[i32],
) {
    // Nothing to record, or no turn to file it under (a line without a number
    // would only be noise; a worklist run has its own number since 清單 6).
    if message_ids.is_empty() || (trace.is_none() && crate::trace::current().is_none()) {
        return;
    }
    let event = AuditEvent {
        ts: Utc::now(),
        event_type: EventType::Reply,
        agent: Some(agent.to_string()),
        source_role: None,
        data: serde_json::json!({
            "kind": DELIVERED_KIND,
            "chat_id": chat_id,
            "message_ids": message_ids,
        }),
    };
    let result = match trace {
        Some(id) => crate::trace::sync_scope(id.clone(), || audit.append(&event)),
        None => audit.append(&event),
    };
    if let Err(e) = result {
        tracing::warn!(target: "kage::trace", error = %e, "delivery record not written");
    }
}

/// The message `/trace` was sent in reply to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyTarget {
    /// Its Telegram message id.
    pub message_id: i32,
    /// Sent by a bot (kage) rather than a person.
    pub from_bot: bool,
}

/// The reply `/trace` should look up, from the replied-to message's facts.
///
/// In a forum topic every message sent without pressing "reply" points at
/// the topic's opening service message (its id is the thread id) — that is
/// not a reply he chose, so it counts as none.
pub fn reply_target_from(
    thread_id: Option<i32>,
    reply_id: i32,
    reply_is_topic_root: bool,
    reply_from_bot: bool,
) -> Option<ReplyTarget> {
    if reply_is_topic_root || thread_id == Some(reply_id) {
        return None;
    }
    Some(ReplyTarget { message_id: reply_id, from_bot: reply_from_bot })
}

/// What a lookup found, before the journal is counted.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    /// The turn's number (not shown to him).
    pub trace: String,
    /// The replied-to message was kage's.
    pub via_bot_message: bool,
    /// Agents in order of first appearance.
    pub agents: Vec<String>,
    /// Models named in the conversation log, in order, no repeats.
    pub models: Vec<String>,
    /// First and last audit event.
    pub start: DateTime<Utc>,
    /// Last audit event.
    pub end: DateTime<Utc>,
    /// Audit events by `event_type`.
    pub events: BTreeMap<String, usize>,
    /// KAGE_ASK decisions: (target agent, verdict).
    pub asks: Vec<(String, String)>,
    /// Conversation-log lines carrying the number.
    pub conversation_lines: usize,
}

/// Journal side of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalCount {
    /// Lines carrying the number.
    Lines(usize),
    /// Could not read the journal; the reason.
    Unavailable(String),
}

/// Text for "/trace without replying to anything".
pub const USAGE: &str = "用法：回覆某一則訊息（你的或 kage 的）打 /trace，我列那一輪做了什麼。";

/// Find the turn and gather everything kage itself wrote about it.
///
/// `Err` carries the text to send back (usage / not found).
pub fn lookup(
    audit_dir: &Path,
    repos: &[(String, PathBuf)],
    chat_id: i64,
    thread_id: Option<i32>,
    reply: Option<ReplyTarget>,
) -> Result<Found, String> {
    let Some(reply) = reply else {
        return Err(USAGE.to_string());
    };
    let files = audit_files_newest_first(audit_dir, AUDIT_DAYS);
    let trace = if reply.from_bot {
        match find_delivery(&files, chat_id, reply.message_id) {
            Some(t) => t,
            None => return Err(NOT_FOUND_BOT.to_string()),
        }
    } else {
        TraceId::for_message(chat_id, thread_id, reply.message_id)
            .as_str()
            .to_string()
    };
    let Some(mut found) = collect_audit(&files, &trace) else {
        return Err(NOT_FOUND_HUMAN.to_string());
    };
    found.via_bot_message = reply.from_bot;
    let (lines, models) = count_conversation(repos, &found.agents, &trace);
    found.conversation_lines = lines;
    found.models = models;
    Ok(found)
}

const NOT_FOUND_BOT: &str = "找不到這則 kage 訊息屬於哪一輪。kage 送出的訊息要 v0.0.177 之後才有記錄；之前的請改回覆你當時問的那一則。";
const NOT_FOUND_HUMAN: &str = "找不到這則訊息那一輪的紀錄：可能它沒有觸發回合（跟別則合併送出、或是指令），或早於 10/25 09:24（v0.0.168 才開始記），或超過兩週。";

/// `<audit_dir>/raw/*.jsonl`, newest first, at most `days` files.
pub fn audit_files_newest_first(audit_dir: &Path, days: usize) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(audit_dir.join("raw"))
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files.reverse();
    files.truncate(days);
    files
}

fn read_json_lines(path: &Path, needle: &str) -> Vec<serde_json::Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|l| l.contains(needle))
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Which turn put message `message_id` of `chat_id` on screen.
pub fn find_delivery(files: &[PathBuf], chat_id: i64, message_id: i32) -> Option<String> {
    for f in files {
        for v in read_json_lines(f, DELIVERED_KIND) {
            let data = &v["data"];
            if v["event_type"] != "reply" || data["kind"] != DELIVERED_KIND {
                continue;
            }
            if data["chat_id"].as_i64() != Some(chat_id) {
                continue;
            }
            let hit = data["message_ids"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|x| x.as_i64() == Some(message_id as i64)));
            if hit {
                if let Some(t) = v["trace"].as_str() {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

/// Every audit event carrying `trace`. `None` when there is none.
pub fn collect_audit(files: &[PathBuf], trace: &str) -> Option<Found> {
    let needle = format!("\"trace\":\"{trace}\"");
    let mut agents: Vec<String> = Vec::new();
    let mut events: BTreeMap<String, usize> = BTreeMap::new();
    let mut asks: Vec<(String, String)> = Vec::new();
    let mut start: Option<DateTime<Utc>> = None;
    let mut end: Option<DateTime<Utc>> = None;
    for f in files {
        for v in read_json_lines(f, &needle) {
            if v["trace"].as_str() != Some(trace) {
                continue;
            }
            let Some(ts) = v["ts"]
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|t| t.with_timezone(&Utc))
            else {
                continue;
            };
            start = Some(start.map_or(ts, |s| s.min(ts)));
            end = Some(end.map_or(ts, |e| e.max(ts)));
            let kind = v["event_type"].as_str().unwrap_or("?").to_string();
            if let Some(a) = v["agent"].as_str() {
                if !agents.iter().any(|x| x == a) {
                    agents.push(a.to_string());
                }
            }
            let data = &v["data"];
            if kind == "cross_domain" {
                if let (Some(target), Some(verdict)) =
                    (data["target_agent"].as_str(), data["verdict"].as_str())
                {
                    asks.push((target.to_string(), verdict.to_string()));
                }
            }
            *events.entry(kind).or_default() += 1;
        }
    }
    Some(Found {
        trace: trace.to_string(),
        via_bot_message: false,
        agents,
        models: Vec::new(),
        start: start?,
        end: end?,
        events,
        asks,
        conversation_lines: 0,
    })
}

/// Lines in the agents' `memory/conversation-log.jsonl` carrying `trace`,
/// and the models they name. Only the agents the audit saw are read.
pub fn count_conversation(
    repos: &[(String, PathBuf)],
    agents: &[String],
    trace: &str,
) -> (usize, Vec<String>) {
    let needle = format!("\"trace\":\"{trace}\"");
    let mut lines = 0;
    let mut models: Vec<String> = Vec::new();
    for (name, repo) in repos {
        if !agents.iter().any(|a| a == name) {
            continue;
        }
        let path = crate::kokoro::repo_files::CONVERSATION_LOG.path(repo);
        for v in read_json_lines(&path, &needle) {
            if v["trace"].as_str() != Some(trace) {
                continue;
            }
            lines += 1;
            if let Some(m) = v["model"].as_str() {
                if !models.iter().any(|x| x == m) {
                    models.push(m.to_string());
                }
            }
        }
    }
    (lines, models)
}

/// Does a journal line carry exactly this number? `trace=t2-m5` must not
/// match a line about `t2-m55`.
pub fn line_has_trace(line: &str, trace: &str) -> bool {
    let needle = format!("trace={trace}");
    let mut rest = line;
    while let Some(i) = rest.find(&needle) {
        let after = &rest[i + needle.len()..];
        match after.chars().next() {
            Some(c) if c.is_ascii_alphanumeric() || c == '-' || c == '_' => {
                rest = after;
            }
            _ => return true,
        }
    }
    false
}

/// Count kage's journal lines for the turn, between two minutes before its
/// first event and two minutes after its last.
pub async fn count_journal(trace: &str, start: DateTime<Utc>, end: DateTime<Utc>) -> JournalCount {
    let since = format!("@{}", (start - chrono::Duration::minutes(2)).timestamp());
    let until = format!("@{}", (end + chrono::Duration::minutes(2)).timestamp());
    let mut cmd = tokio::process::Command::new("journalctl");
    cmd.args(["-u", "kage", "--no-pager", "-o", "cat", "--since", &since, "--until", &until]);
    count_lines_from(cmd, trace).await
}

/// Run `cmd` and count its stdout lines carrying `trace`.
pub async fn count_lines_from(mut cmd: tokio::process::Command, trace: &str) -> JournalCount {
    match cmd.output().await {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            JournalCount::Lines(text.lines().filter(|l| line_has_trace(l, trace)).count())
        }
        Ok(o) => JournalCount::Unavailable(format!("journalctl 離開碼 {}", o.status.code().unwrap_or(-1))),
        Err(e) => JournalCount::Unavailable(format!("journalctl 跑不起來：{e}")),
    }
}

fn taipei(t: DateTime<Utc>) -> DateTime<FixedOffset> {
    t.with_timezone(&FixedOffset::east_opt(8 * 3600).expect("UTC+8"))
}

/// "45 秒" / "3 分 5 秒" / "1 小時 2 分".
pub fn format_duration(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 60 {
        format!("{secs} 秒")
    } else if secs < 3600 {
        format!("{} 分 {} 秒", secs / 60, secs % 60)
    } else {
        format!("{} 小時 {} 分", secs / 3600, (secs % 3600) / 60)
    }
}

/// The reply. Never contains the number.
pub fn format_report(f: &Found, journal: &JournalCount) -> String {
    let mut out = Vec::new();
    out.push(if f.via_bot_message {
        "這則 kage 訊息那一輪：".to_string()
    } else {
        "這則訊息那一輪：".to_string()
    });
    let agents = if f.agents.is_empty() { "沒記到".to_string() } else { f.agents.join("、") };
    out.push(format!("agent：{agents}"));
    let models = if f.models.is_empty() { "對話紀錄沒記到".to_string() } else { f.models.join("、") };
    out.push(format!("模型：{models}"));
    let (s, e) = (taipei(f.start), taipei(f.end));
    let end_fmt = if s.date_naive() == e.date_naive() { "%H:%M:%S" } else { "%m/%d %H:%M:%S" };
    out.push(format!(
        "時間：{} → {}（{}）",
        s.format("%m/%d %H:%M:%S"),
        e.format(end_fmt),
        format_duration((f.end - f.start).num_seconds())
    ));
    if f.asks.is_empty() {
        out.push("KAGE_ASK：沒有".to_string());
    } else {
        let list: Vec<String> = f.asks.iter().map(|(t, v)| format!("{t}（{v}）")).collect();
        out.push(format!("KAGE_ASK：{} 次：{}", f.asks.len(), list.join("、")));
    }
    let total: usize = f.events.values().sum();
    let kinds: Vec<String> = f.events.iter().map(|(k, n)| format!("{k} {n}")).collect();
    out.push(format!("稽核：{total} 筆（{}）", kinds.join("、")));
    out.push(format!("對話紀錄：{} 行", f.conversation_lines));
    out.push(match journal {
        JournalCount::Lines(n) => format!("journal：{n} 行（約保留 9 天）"),
        JournalCount::Unavailable(why) => format!("journal：讀不到（{why}）"),
    });
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::FileAuditWriter;
    use chrono::TimeZone;
    use tempfile::TempDir;

    fn write_audit(dir: &Path, day: &str, lines: &[serde_json::Value]) {
        std::fs::create_dir_all(dir.join("raw")).unwrap();
        let body: Vec<String> = lines.iter().map(|v| v.to_string()).collect();
        std::fs::write(dir.join("raw").join(format!("{day}.jsonl")), body.join("\n") + "\n").unwrap();
    }

    fn ev(ts: &str, kind: &str, agent: Option<&str>, trace: &str, data: serde_json::Value) -> serde_json::Value {
        let mut v = serde_json::json!({"ts": ts, "event_type": kind, "data": data, "trace": trace});
        if let Some(a) = agent {
            v["agent"] = serde_json::json!(a);
        }
        v
    }

    fn sample(dir: &Path) {
        write_audit(
            dir,
            "2030-01-02",
            &[
                ev("2030-01-02T05:09:15Z", "inbound", None, "t87-m7002", serde_json::json!({"chat_id": -100})),
                ev("2030-01-02T05:09:15.5Z", "route", Some("編輯"), "t87-m7002", serde_json::json!({})),
                ev("2030-01-02T05:09:30Z", "cross_domain", Some("編輯"), "t87-m7002",
                    serde_json::json!({"target_agent": "小綠隊", "verdict": "granted"})),
                ev("2030-01-02T05:09:31Z", "cross_domain", Some("編輯"), "t87-m7002",
                    serde_json::json!({"kind": "kage_ask_relay", "target_agent": "小綠隊"})),
                ev("2030-01-02T05:10:00Z", "reply", Some("編輯"), "t87-m7002", serde_json::json!({"reply_len": 83})),
                ev("2030-01-02T05:10:00Z", "reply", Some("編輯"), "t87-m7002",
                    serde_json::json!({"kind": "delivered", "chat_id": -100, "message_ids": [30405, 30406]})),
                // A neighbour whose number starts with the same digits.
                ev("2030-01-02T05:11:00Z", "inbound", None, "t87-m70020", serde_json::json!({})),
            ],
        );
    }

    fn repo_with_log(root: &Path, name: &str, lines: &[serde_json::Value]) -> (String, PathBuf) {
        let repo = root.join(name);
        std::fs::create_dir_all(repo.join("memory")).unwrap();
        let body: Vec<String> = lines.iter().map(|v| v.to_string()).collect();
        std::fs::write(repo.join("memory/conversation-log.jsonl"), body.join("\n") + "\n").unwrap();
        (name.to_string(), repo)
    }

    #[test]
    fn a_persons_message_is_its_own_turn() {
        let dir = TempDir::new().unwrap();
        sample(dir.path());
        let repos = vec![repo_with_log(
            dir.path(),
            "編輯",
            &[
                serde_json::json!({"role": "user", "trace": "t87-m7002", "text": "q"}),
                serde_json::json!({"role": "agent", "trace": "t87-m7002", "model": "claude-opus-5-5"}),
                serde_json::json!({"role": "agent", "trace": "t87-m7002", "model": "claude-opus-5-5", "quiet": true}),
                serde_json::json!({"role": "agent", "trace": "t87-m70020", "model": "gpt-6.1-sol"}),
            ],
        )];
        let audit = dir.path();
        let f = lookup(audit, &repos, -100, Some(87), Some(ReplyTarget { message_id: 7002, from_bot: false }))
            .unwrap();
        assert_eq!(f.trace, "t87-m7002");
        assert_eq!(f.agents, vec!["編輯".to_string()]);
        assert_eq!(f.models, vec!["claude-opus-5-5".to_string()]);
        assert_eq!(f.conversation_lines, 3);
        assert_eq!(f.events.get("cross_domain"), Some(&2));
        assert_eq!(f.events.get("reply"), Some(&2));
        assert_eq!(f.events.values().sum::<usize>(), 6, "the m70020 neighbour must not count");
        assert_eq!(f.asks, vec![("小綠隊".to_string(), "granted".to_string())]);
        assert_eq!((f.end - f.start).num_seconds(), 45);
        assert!(!f.via_bot_message);
    }

    #[test]
    fn a_kage_message_is_found_through_its_delivery_record() {
        let dir = TempDir::new().unwrap();
        sample(dir.path());
        let f = lookup(dir.path(), &[], -100, Some(87), Some(ReplyTarget { message_id: 30406, from_bot: true }))
            .unwrap();
        assert_eq!(f.trace, "t87-m7002");
        assert!(f.via_bot_message);
    }

    #[test]
    fn a_kage_message_in_another_chat_does_not_match() {
        let dir = TempDir::new().unwrap();
        sample(dir.path());
        let err = lookup(dir.path(), &[], -999, Some(87), Some(ReplyTarget { message_id: 30406, from_bot: true }))
            .unwrap_err();
        assert_eq!(err, NOT_FOUND_BOT);
    }

    #[test]
    fn only_delivery_records_link_a_kage_message() {
        let dir = TempDir::new().unwrap();
        write_audit(
            dir.path(),
            "2030-01-02",
            &[
                // A reply event that is not a delivery record.
                ev("2030-01-02T05:00:00Z", "reply", Some("a"), "t2-m1",
                    serde_json::json!({"chat_id": -100, "message_ids": [900]})),
                // Something else that happens to say "delivered".
                ev("2030-01-02T05:00:01Z", "anomaly", Some("a"), "t2-m2",
                    serde_json::json!({"kind": "delivered", "chat_id": -100, "message_ids": [901]})),
            ],
        );
        let files = audit_files_newest_first(dir.path(), 1);
        assert_eq!(find_delivery(&files, -100, 900), None);
        assert_eq!(find_delivery(&files, -100, 901), None);
    }

    #[test]
    fn unknown_and_missing_reply_say_so() {
        let dir = TempDir::new().unwrap();
        sample(dir.path());
        assert_eq!(lookup(dir.path(), &[], -100, Some(2), None).unwrap_err(), USAGE);
        assert_eq!(
            lookup(dir.path(), &[], -100, Some(2), Some(ReplyTarget { message_id: 1, from_bot: false })).unwrap_err(),
            NOT_FOUND_HUMAN
        );
        assert_eq!(
            lookup(dir.path(), &[], -100, Some(2), Some(ReplyTarget { message_id: 1, from_bot: true })).unwrap_err(),
            NOT_FOUND_BOT
        );
    }

    #[test]
    fn the_topic_root_is_not_a_chosen_reply() {
        assert_eq!(reply_target_from(Some(2), 2, false, false), None, "reply id == thread id");
        assert_eq!(reply_target_from(Some(2), 50, true, false), None, "topic-created service message");
        assert_eq!(
            reply_target_from(Some(2), 50, false, true),
            Some(ReplyTarget { message_id: 50, from_bot: true })
        );
        assert_eq!(
            reply_target_from(None, 2, false, false),
            Some(ReplyTarget { message_id: 2, from_bot: false }),
            "General has no thread, so id 2 is a real message"
        );
    }

    #[test]
    fn newest_files_first_and_capped() {
        let dir = TempDir::new().unwrap();
        for d in ["2026-10-01", "2026-10-03", "2026-10-02"] {
            write_audit(dir.path(), d, &[]);
        }
        let files = audit_files_newest_first(dir.path(), 2);
        let names: Vec<String> = files.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["2026-10-03.jsonl", "2026-10-02.jsonl"]);
    }

    #[test]
    fn journal_match_is_exact() {
        assert!(line_has_trace("INFO turn{trace=t2-m5}: kage::bot: x", "t2-m5"));
        assert!(line_has_trace("reply ready agent=a trace=t2-m5 on_screen=[1]", "t2-m5"));
        assert!(line_has_trace("trace=t2-m5", "t2-m5"));
        assert!(!line_has_trace("INFO turn{trace=t2-m55}: x", "t2-m5"));
        assert!(line_has_trace("turn{trace=t2-m55}: a turn{trace=t2-m5}: b", "t2-m5"));
        assert!(!line_has_trace("nothing here", "t2-m5"));
        assert!(!line_has_trace("trace=t2-m5-x", "t2-m5"));
        assert!(!line_has_trace("trace=t2-m5_x", "t2-m5"));
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(format_duration(45), "45 秒");
        assert_eq!(format_duration(185), "3 分 5 秒");
        assert_eq!(format_duration(3720), "1 小時 2 分");
        assert_eq!(format_duration(-3), "0 秒");
        assert_eq!(format_duration(59), "59 秒");
        assert_eq!(format_duration(60), "1 分 0 秒");
        assert_eq!(format_duration(3599), "59 分 59 秒");
        assert_eq!(format_duration(3600), "1 小時 0 分");
    }

    #[tokio::test]
    async fn journal_lines_are_counted_and_failures_said() {
        let mut ok = tokio::process::Command::new("sh");
        ok.args(["-c", "printf 'a turn{trace=t2-m5}: x\\nb turn{trace=t2-m55}: y\\nc trace=t2-m5 z\\n'"]);
        assert_eq!(count_lines_from(ok, "t2-m5").await, JournalCount::Lines(2));
        let mut bad = tokio::process::Command::new("sh");
        bad.args(["-c", "echo 'turn{trace=t2-m5}'; exit 3"]);
        assert_eq!(
            count_lines_from(bad, "t2-m5").await,
            JournalCount::Unavailable("journalctl 離開碼 3".into())
        );
        let missing = tokio::process::Command::new("/nonexistent/journalctl");
        assert!(matches!(count_lines_from(missing, "t2-m5").await, JournalCount::Unavailable(_)));
    }

    fn found() -> Found {
        let mut events = BTreeMap::new();
        events.insert("dispatch".to_string(), 1);
        events.insert("reply".to_string(), 2);
        Found {
            trace: "t2-m777".into(),
            via_bot_message: true,
            agents: vec!["總管".into(), "財務".into()],
            models: vec!["claude-opus-5-5".into()],
            start: Utc.with_ymd_and_hms(2030, 1, 2, 5, 9, 15).unwrap(),
            end: Utc.with_ymd_and_hms(2030, 1, 2, 5, 10, 0).unwrap(),
            events,
            asks: vec![("財務".into(), "granted".into())],
            conversation_lines: 2,
        }
    }

    #[test]
    fn report_lists_everything_but_the_number() {
        let text = format_report(&found(), &JournalCount::Lines(14));
        assert!(!text.contains("t2-m777"), "the number is not for reading: {text}");
        for want in [
            "這則 kage 訊息那一輪",
            "agent：總管、財務",
            "模型：claude-opus-5-5",
            "時間：01/02 13:09:15 → 13:10:00（45 秒）",
            "KAGE_ASK：1 次：財務（granted）",
            "稽核：3 筆（dispatch 1、reply 2）",
            "對話紀錄：2 行",
            "journal：14 行",
        ] {
            assert!(text.contains(want), "missing {want:?} in {text}");
        }
    }

    #[test]
    fn report_says_when_things_are_missing() {
        let mut f = found();
        f.asks.clear();
        f.models.clear();
        f.via_bot_message = false;
        f.end = Utc.with_ymd_and_hms(2030, 1, 2, 16, 30, 0).unwrap();
        let text = format_report(&f, &JournalCount::Unavailable("journalctl 離開碼 1".into()));
        assert!(text.starts_with("這則訊息那一輪"));
        assert!(text.contains("KAGE_ASK：沒有"));
        assert!(text.contains("模型：對話紀錄沒記到"));
        assert!(text.contains("journal：讀不到（journalctl 離開碼 1）"));
        assert!(text.contains("→ 01/03 00:30:00"), "a turn crossing midnight shows the date: {text}");
    }

    #[tokio::test]
    async fn delivery_record_carries_the_given_number_outside_any_turn() {
        let dir = TempDir::new().unwrap();
        let writer = FileAuditWriter::new(dir.path()).unwrap();
        let id = TraceId::for_message(-100, Some(3), 9);
        record_delivery(&writer, Some(&id), "總管", -100, &[41, 42]);
        record_delivery(&writer, Some(&id), "總管", -100, &[]);
        let files = audit_files_newest_first(dir.path(), 1);
        assert_eq!(find_delivery(&files, -100, 42).as_deref(), Some("t3-m9"));
        let lines = std::fs::read_to_string(&files[0]).unwrap();
        assert_eq!(lines.lines().count(), 1, "empty id list writes nothing");
    }

    #[tokio::test]
    async fn delivery_record_inside_a_turn_uses_the_current_number() {
        let dir = TempDir::new().unwrap();
        let writer = FileAuditWriter::new(dir.path()).unwrap();
        let id = TraceId::for_message(-100, Some(4), 10);
        crate::trace::scope(id, async { record_delivery(&writer, None, "總管", -100, &[7]) }).await;
        let files = audit_files_newest_first(dir.path(), 1);
        assert_eq!(find_delivery(&files, -100, 7).as_deref(), Some("t4-m10"));
    }

    #[test]
    fn no_turn_no_record() {
        let dir = TempDir::new().unwrap();
        let writer = FileAuditWriter::new(dir.path()).unwrap();
        record_delivery(&writer, None, "總管", -100, &[7]);
        let files = audit_files_newest_first(dir.path(), 1);
        assert!(files.is_empty(), "outside a turn with no number, nothing is written");
    }
}
