
use chrono::{DateTime, FixedOffset, Utc};
use std::fmt;
use std::future::Future;

tokio::task_local! {
    static CURRENT: TraceId;
}

/// A turn's tracking number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceId(String);

impl TraceId {
    /// Number for a turn started by a Telegram message.
    ///
    /// - forum topic → `t<thread>-m<id>` (supergroup message ids are unique
    ///   across the whole group, so the thread is for the reader, not for
    ///   uniqueness)
    /// - General / non-forum group → `g-m<id>`
    /// - private chat (positive chat id) → `p<chat>-m<id>`; private message ids
    ///   are only unique inside one chat, so the chat is part of the number
    pub fn for_message(chat_id: i64, thread_id: Option<i32>, message_id: i32) -> Self {
        if chat_id > 0 {
            return Self(format!("p{chat_id}-m{message_id}"));
        }
        match thread_id {
            Some(t) => Self(format!("t{t}-m{message_id}")),
            None => Self(format!("g-m{message_id}")),
        }
    }

    /// Number for a scheduled turn: job id (or name when the job has none)
    /// plus the Taipei minute it fired.
    pub fn for_cron(job_id: Option<u32>, job_name: &str, started: DateTime<Utc>) -> Self {
        let tw = started.with_timezone(&FixedOffset::east_opt(8 * 3600).expect("UTC+8"));
        let stamp = tw.format("%m%d%H%M");
        match job_id {
            Some(id) => Self(format!("c{id}-{stamp}")),
            None => Self(format!("c{job_name}-{stamp}")),
        }
    }

    /// The number as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The number of the turn this task is running, if any.
pub fn current() -> Option<TraceId> {
    CURRENT.try_with(|t| t.clone()).ok()
}

/// Run `fut` with `id` as the current number.
pub async fn scope<F: Future>(id: TraceId, fut: F) -> F::Output {
    CURRENT.scope(id, fut).await
}

pub fn sync_scope<R>(id: TraceId, f: impl FnOnce() -> R) -> R {
    CURRENT.sync_scope(id, f)
}

/// Add `"trace": <current number>` to a JSON object. Leaves the value alone
/// when there is no current number, when it is not an object, or when it
/// already carries a `trace` (a caller that set one on purpose wins).
pub fn stamp(value: &mut serde_json::Value) {
    let Some(id) = current() else { return };
    if let Some(obj) = value.as_object_mut() {
        obj.entry("trace")
            .or_insert_with(|| serde_json::Value::String(id.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn forum_topic_message_is_named_after_thread_and_message() {
        let id = TraceId::for_message(-1003000000000, Some(2), 100);
        assert_eq!(id.as_str(), "t2-m100");
    }

    #[test]
    fn general_topic_has_no_thread() {
        assert_eq!(TraceId::for_message(-100300, None, 7).as_str(), "g-m7");
    }

    #[test]
    fn private_chat_keeps_the_chat_in_the_number() {
        // Two different private chats can both have message 5.
        let a = TraceId::for_message(111, None, 5);
        let b = TraceId::for_message(222, None, 5);
        assert_ne!(a, b);
        assert_eq!(a.as_str(), "p111-m5");
    }

    #[test]
    fn cron_number_uses_job_id_and_taipei_minute() {
        let started = Utc.with_ymd_and_hms(2030, 1, 1, 18, 6, 30).unwrap();
        assert_eq!(TraceId::for_cron(Some(15), "x", started).as_str(), "c15-01020206");
        assert_eq!(
            TraceId::for_cron(None, "nightly", started).as_str(),
            "cnightly-01020206"
        );
    }

    /// Call-site guard: the scheduler's `fire` must open the scope around the
    /// whole job. (The message entry point has a behaviour test in
    /// `bot::pipeline`; firing a real job needs a bot, so this one reads the
    /// source.) Test section cut off, comments stripped, needles built at run
    /// time so this file cannot satisfy itself.
    #[test]
    fn scheduler_fire_opens_the_trace_scope() {
        let src = include_str!("cron/scheduler.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        let code: String = prod
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let head = ["async fn ", "fire(self: &Arc<Self>, job: &CronJob, due: chrono::DateTime<Utc>, trigger: RunTrigger)"].concat();
        let start = code.find(&head).expect("fire() still exists");
        let body = &code[start..];
        let body = &body[..body.find("\n    }\n").expect("end of fire")];
        let scope = ["trace::", "scope(", "trace, self.", "fire_traced(job, started, due, trigger)"].concat();
        let make = ["TraceId::", "for_cron(job.id"].concat();
        assert!(body.contains(&make), "fire() must name the turn after the job");
        assert!(body.contains(&scope), "fire() must run the job inside the scope");
    }

    #[tokio::test]
    async fn current_is_set_only_inside_scope() {
        assert!(current().is_none());
        let id = TraceId::for_message(-1, Some(3), 9);
        let seen = scope(id.clone(), async { current() }).await;
        assert_eq!(seen, Some(id));
        assert!(current().is_none());
    }

    #[tokio::test]
    async fn stamp_adds_trace_inside_scope_and_never_overwrites() {
        let mut outside = serde_json::json!({"a": 1});
        stamp(&mut outside);
        assert!(outside.get("trace").is_none(), "no number outside a turn");

        let id = TraceId::for_message(-1, Some(3), 9);
        let (fresh, preset) = scope(id, async {
            let mut fresh = serde_json::json!({"a": 1});
            stamp(&mut fresh);
            let mut preset = serde_json::json!({"trace": "mine"});
            stamp(&mut preset);
            (fresh, preset)
        })
        .await;
        assert_eq!(fresh["trace"], "t3-m9");
        assert_eq!(preset["trace"], "mine");
    }
}
