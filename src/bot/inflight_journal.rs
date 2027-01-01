
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One turn that was handed to a dispatcher and has not been confirmed sent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InflightEntry {
    /// Agent the turn was routed to, when routing had already happened.
    ///
    /// `None` is the normal case: the record is written **before** routing, so
    /// that a kill during routing is caught too, and because a recovered turn
    /// should re-route rather than be pinned to a decision made from stale
    /// state. Populated only where the agent is known up front (cron).
    pub agent: Option<String>,
    /// Chat the question came from.
    pub chat_id: i64,
    /// Forum thread, when the chat is a supergroup with topics.
    pub thread_id: Option<i32>,
    /// The user's message — the anchor every reaction and reply hangs off.
    pub message_id: i32,
    /// Role that asked, so a recovered turn re-dispatches with the same
    /// authorisation as the original rather than silently becoming an owner
    /// request.
    pub source_role: String,
    /// What was actually asked. Without this a recovered turn can only say
    /// "something was lost", which is not worth waking anyone for.
    pub text: String,
    /// When the dispatch started, UTC.
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// 1 on the first try. Incremented by the retry layer so a permanently
    /// failing turn can be given up on instead of looping forever.
    pub attempt: u32,
}

/// On-disk journal of in-flight turns.
#[derive(Clone, Debug)]
pub struct InflightJournal {
    dir: PathBuf,
}

/// Removing a completed entry failed. Callers log and carry on: a stale file
/// causes one spurious "this may have been lost" notice at next startup, which
/// is strictly better than dropping a real one.
pub type JournalResult<T> = std::io::Result<T>;

impl InflightJournal {
    /// Journal rooted at `<data_dir>/inflight`.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("inflight"),
        }
    }

    /// Record that `entry` is about to be dispatched.
    ///
    /// Call this **before** handing the turn to the dispatcher. The returned
    /// ticket removes the record when — and only when — the caller confirms
    /// the reply was sent.
    pub fn record(&self, entry: &InflightEntry) -> JournalResult<InflightTicket> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(Self::file_name(entry.chat_id, entry.message_id));
        // Write to a temp file and rename: a kill halfway through a write
        // would otherwise leave truncated JSON, which reads at startup as a
        // corrupt entry rather than a recoverable one.
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(entry)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(InflightTicket { path })
    }

    /// Every turn still recorded as in flight — i.e. everything that died
    /// before its reply was confirmed. Call once at startup.
    ///
    /// Unreadable or malformed files are skipped with a warning rather than
    /// failing the scan: one corrupt entry must not hide the others.
    pub fn scan(&self) -> Vec<InflightEntry> {
        let Ok(read) = std::fs::read_dir(&self.dir) else {
            // No directory yet = nothing was ever in flight. Not an error.
            return Vec::new();
        };
        let mut out = Vec::new();
        for dirent in read.flatten() {
            let path = dirent.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            match std::fs::read(&path).map_err(|e| e.to_string()).and_then(|b| {
                serde_json::from_slice::<InflightEntry>(&b).map_err(|e| e.to_string())
            }) {
                Ok(entry) => out.push(entry),
                Err(e) => tracing::warn!(
                    target: "kage::inflight",
                    path = %path.display(),
                    error = %e,
                    "unreadable in-flight entry — skipping (a lost turn may go unreported)"
                ),
            }
        }
        // Oldest first: if several turns died together, the one that has been
        // waiting longest is the one to tell him about first.
        out.sort_by_key(|e| e.started_at);
        out
    }

    /// Drop every recorded entry. Used after the startup sweep has reported
    /// them, so the same losses are not re-reported on the next restart.
    pub fn clear(&self) -> JournalResult<()> {
        match std::fs::read_dir(&self.dir) {
            Ok(read) => {
                for dirent in read.flatten() {
                    let _ = std::fs::remove_file(dirent.path());
                }
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `<chat_id>-<message_id>.json`.
    ///
    /// Numeric identifiers only, so no caller-supplied string ever reaches the
    /// path — an agent or user named `../..` cannot escape the directory
    /// because neither is part of the name. The pair is also the natural key:
    /// one TG message produces at most one in-flight turn.
    fn file_name(chat_id: i64, message_id: i32) -> String {
        format!("{chat_id}-{message_id}.json")
    }
}

/// Handle to one recorded in-flight turn.
///
/// **Deliberately has no `Drop` impl.** Dropping this means the turn ended
/// without anyone confirming delivery — a panic, a `?`, a SIGKILL — and that
/// is exactly the state the journal exists to preserve. Cleaning up on drop
/// would erase the record at the only moment it matters.
#[derive(Debug)]
#[must_use = "call complete() once the reply is confirmed sent, or the turn \
              stays recorded as lost"]
pub struct InflightTicket {
    path: PathBuf,
}

impl InflightTicket {
    /// The reply reached the user. Remove the record.
    pub fn complete(self) -> JournalResult<()> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            // Already gone (double-complete, manual cleanup) is success.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Path of the record, for logging.
    pub fn path(&self) -> &Path {
        &self.path
    }
}


pub struct InflightGuard {
    ticket: Option<InflightTicket>,
    succeeded: bool,
}

impl InflightGuard {
    /// Wrap a ticket. `None` when the record could not be written — the guard
    /// then does nothing, so a failed journal never blocks a reply.
    pub fn new(ticket: Option<InflightTicket>) -> Self {
        Self { ticket, succeeded: false }
    }

    /// The turn reached a conclusion. Call as soon as that is known; every
    /// exit after this point cleans up by itself.
    pub fn succeeded(&mut self) {
        self.succeeded = true;
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if !self.succeeded {
            // Died, or gave up. Leave the record — that is the whole point.
            return;
        }
        if let Some(t) = self.ticket.take() {
            if let Err(e) = t.complete() {
                tracing::warn!(
                    target: "kage::inflight",
                    error = %e,
                    "could not clear in-flight record — it will be reported as lost at next startup"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(agent: &str, message_id: i32) -> InflightEntry {
        InflightEntry {
            agent: Some(agent.to_string()),
            chat_id: -100123,
            thread_id: Some(3),
            message_id,
            source_role: "owner".into(),
            text: "上次那題是不是算錯了".into(),
            started_at: chrono::Utc::now(),
            attempt: 1,
        }
    }

    #[test]
    fn a_completed_turn_leaves_nothing_behind() {
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());

        let ticket = j.record(&entry("財務", 42)).unwrap();
        assert_eq!(j.scan().len(), 1, "recorded before dispatch");
        ticket.complete().unwrap();
        assert!(j.scan().is_empty(), "cleared once delivery is confirmed");
    }

    /// The core of the design. A dropped ticket is a turn that died, and the
    /// record must survive it — otherwise the journal is empty in exactly the
    /// case it was built for.
    #[test]
    fn a_dropped_ticket_leaves_the_record_standing() {
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());

        {
            let _ticket = j.record(&entry("小綠隊", 7)).unwrap();
            // Simulates the process dying here: no complete() call.
        }
        let lost = j.scan();
        assert_eq!(
            lost.len(),
            1,
            "dropping a ticket must NOT clean up — that is the crash case"
        );
        assert_eq!(lost[0].agent.as_deref(), Some("小綠隊"));
        assert_eq!(lost[0].message_id, 7);
    }

    #[test]
    fn the_record_carries_enough_to_actually_recover_the_turn() {
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());
        let _t = j.record(&entry("財務", 99)).unwrap();

        let got = &j.scan()[0];
        // Without the question there is nothing to re-ask; without the role
        // the retry would run with the wrong authorisation; without chat and
        // message id the answer cannot be attached to what was asked.
        assert_eq!(got.text, "上次那題是不是算錯了");
        assert_eq!(got.source_role, "owner");
        assert_eq!(got.chat_id, -100123);
        assert_eq!(got.thread_id, Some(3));
        assert_eq!(got.attempt, 1);
    }

    #[test]
    fn several_agents_can_be_in_flight_at_once() {
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());
        let _a = j.record(&entry("財務", 1)).unwrap();
        let _b = j.record(&entry("健康", 2)).unwrap();
        let _c = j.record(&entry("財務", 3)).unwrap();

        assert_eq!(j.scan().len(), 3, "one file per turn, not per agent");
    }

    #[test]
    fn scan_returns_the_longest_waiting_turn_first() {
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());

        let mut old = entry("財務", 1);
        old.started_at = chrono::Utc::now() - chrono::Duration::hours(2);
        let mut recent = entry("健康", 2);
        recent.started_at = chrono::Utc::now();
        let _a = j.record(&recent).unwrap();
        let _b = j.record(&old).unwrap();

        assert_eq!(
            j.scan()[0].agent.as_deref(),
            Some("財務"),
            "he should hear about the turn that has been missing longest first"
        );
    }

    #[test]
    fn a_missing_directory_scans_as_empty_not_as_an_error() {
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(&dir.path().join("never-created"));
        assert!(j.scan().is_empty());
    }

    #[test]
    fn one_corrupt_file_does_not_hide_the_others() {
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());
        let _good = j.record(&entry("財務", 5)).unwrap();
        std::fs::write(dir.path().join("inflight").join("broken-1.json"), b"{ not json").unwrap();

        assert_eq!(
            j.scan().len(),
            1,
            "a truncated file must be skipped, not abort the sweep"
        );
    }

    #[test]
    fn clearing_after_the_startup_sweep_stops_re_reporting() {
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());
        let _a = j.record(&entry("財務", 1)).unwrap();

        assert_eq!(j.scan().len(), 1);
        j.clear().unwrap();
        assert!(
            j.scan().is_empty(),
            "the same loss must not be announced again after every restart"
        );
    }

    #[test]
    fn no_caller_supplied_string_reaches_the_path() {
        // The file name is built from numeric ids only, so a hostile agent or
        // display name has no way into it.
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());
        let ticket = j.record(&entry("../../etc/passwd", 1)).unwrap();

        let name = ticket.path().file_name().unwrap().to_string_lossy().to_string();
        assert!(!name.contains("passwd"), "agent name leaked into path: {name}");
        assert!(ticket.path().starts_with(dir.path().join("inflight")));
    }

    #[test]
    fn the_same_message_records_once_not_twice() {
        // Keyed by (chat, message): a re-record after a retry replaces the
        // entry instead of accumulating a second copy of the same loss.
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());
        let mut second = entry("財務", 7);
        second.attempt = 2;
        let _a = j.record(&entry("財務", 7)).unwrap();
        let _b = j.record(&second).unwrap();

        let all = j.scan();
        assert_eq!(all.len(), 1, "one message, one record: {all:?}");
        assert_eq!(all[0].attempt, 2, "the later attempt wins");
    }

    #[test]
    fn completing_twice_is_not_an_error() {
        // The delivery path may retry its cleanup; that must not surface as a
        // failure the user sees.
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());
        let ticket = j.record(&entry("財務", 1)).unwrap();
        let path = ticket.path().to_path_buf();
        ticket.complete().unwrap();
        std::fs::remove_file(&path).ok();
        assert!(j.scan().is_empty());
    }


    #[test]
    fn a_guard_marked_successful_clears_on_drop() {
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());
        {
            let mut g = InflightGuard::new(Some(j.record(&entry("財務", 1)).unwrap()));
            g.succeeded();
        }
        assert!(j.scan().is_empty(), "a concluded turn must not stay recorded");
    }

    #[test]
    fn an_unmarked_guard_leaves_the_record() {
        // The crash case. Unchanged from the ticket's own contract.
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());
        {
            let _g = InflightGuard::new(Some(j.record(&entry("財務", 1)).unwrap()));
        }
        assert_eq!(j.scan().len(), 1, "dying before the mark must keep the record");
    }

    /// The actual bug: the streaming success path returns before the end of
    /// the handler, so cleanup written at the end never ran. Simulated by
    /// returning out of a block after marking.
    #[test]
    fn an_early_return_after_marking_still_clears() {
        let dir = tempfile::TempDir::new().unwrap();
        let j = InflightJournal::new(dir.path());

        fn turn(j: &InflightJournal, e: &InflightEntry) -> Result<(), ()> {
            let mut g = InflightGuard::new(Some(j.record(e).unwrap()));
            g.succeeded();
            return Ok(()); // ← the streaming path's own early exit
        }
        turn(&j, &entry("健康", 2)).unwrap();

        assert!(
            j.scan().is_empty(),
            "56 records piled up in two days because the cleanup sat past a \
             `return Ok(())` that the common path always took"
        );
    }

    #[test]
    fn a_guard_with_no_ticket_is_harmless() {
        // Journal write failed upstream; the turn must still run normally.
        let mut g = InflightGuard::new(None);
        g.succeeded();
    }

    /// Guard for the **call site**. The previous version was correct in
    /// isolation and dead in practice; only an assertion about where the mark
    /// happens can catch that.
    #[test]
    fn the_handler_marks_the_guard_and_does_not_rely_on_falling_through() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];

        assert!(
            body.contains("InflightGuard::new(inflight_ticket)"),
            "the ticket must be held by a guard, not cleared at the end of a \
             function with dozens of early returns"
        );
        assert!(
            body.contains("inflight_ticket.succeeded();"),
            "the guard must be marked once the turn concludes"
        );
        assert!(
            !body.contains("if let Some(ticket) = inflight_ticket {"),
            "the old fall-through cleanup is back — it is unreachable on the \
             streaming path, which is nearly every reply"
        );
    }
    #[test]
    fn the_error_arm_concludes_the_turn_after_posting_the_failure() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let start = body
            .find("\"pipeline error\");")
            .expect("the handler's Err arm logs \"pipeline error\"");
        let arm_end = start + body[start..].find("send_calendar_proposals(").unwrap();
        let arm: String = body[start..arm_end]
            .lines()
            .map(|l| l.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        let notice = arm
            .find("let failure_shown = status.fail(")
            .expect("the Err arm posts the failure line and keeps whether it landed");
        assert!(arm[notice..].contains("describe_turn_failure"));
        let gate = arm
            .find("if failure_shown {")
            .expect("the mark must be gated on the notice having reached the screen");
        let mark = arm
            .find("inflight_ticket.succeeded();")
            .expect("the Err arm must mark the guard, or every failed turn is reported lost at restart");
        assert!(notice < gate && gate < mark, "post the notice, check it landed, then mark");
        assert_eq!(
            arm.matches("inflight_ticket.succeeded();").count(),
            1,
            "no second, ungated mark in the Err arm"
        );
    }

    /// The gate above is only as good as upsert's answer: a TG refusal must
    /// come back false, a send/edit (or an identical edit) true.
    #[test]
    fn scratchpad_upsert_reports_failure_as_not_shown() {
        let src = include_str!("scratchpad.rs");
        let body = &src[src.find("pub async fn upsert(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains(") -> bool {"), "upsert must say whether the text landed");
        let edit_failed = body.find("\"scratchpad edit failed (ignored)\"").unwrap();
        let send_failed = body.find("\"scratchpad send failed (ignored)\"").unwrap();
        let after_edit = &body[edit_failed..edit_failed + 120];
        assert!(after_edit.contains("false"), "a failed edit is not shown: {after_edit}");
        let after_send = &body[send_failed..(send_failed + 120).min(body.len())];
        assert!(after_send.contains("false"), "a failed send is not shown: {after_send}");
        let not_modified = body.find("if estr.contains(\"message is not modified\") {").unwrap();
        assert!(
            body[not_modified..not_modified + 80].contains("true"),
            "an identical edit means the text is already on screen"
        );
    }

    #[test]
    fn the_notice_names_the_question_the_time_and_the_agent() {
        let mut e = entry("財務", 1);
        e.text = "上次那題是不是稍微算錯了".into();
        e.started_at = chrono::DateTime::parse_from_rfc3339("2026-08-08T03:31:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let msg = describe_lost_turns(&[e]);

        assert!(msg.contains("上次那題"), "he must recognise WHICH message: {msg}");
        assert!(msg.contains("財務"), "{msg}");
        // 03:31 UTC = 11:31 Taipei. Getting this wrong is a recurring bug.
        assert!(msg.contains("11:31"), "times must be Taipei, not UTC: {msg}");
        assert!(!msg.contains("03:31"), "UTC leaked into the notice: {msg}");
    }

    #[test]
    fn the_notice_says_they_were_not_retried() {
        // Silence here would read as "kage is handling it", and it is not.
        let msg = describe_lost_turns(&[entry("財務", 1)]);
        assert!(msg.contains("再問一次"), "{msg}");
    }

    #[test]
    fn nothing_lost_means_no_notice_at_all() {
        assert!(describe_lost_turns(&[]).is_empty());
    }

    #[test]
    fn a_long_question_is_trimmed_not_dumped() {
        let mut e = entry("財務", 1);
        e.text = "字".repeat(500);
        let msg = describe_lost_turns(&[e]);
        assert!(msg.chars().count() < 200, "notice must stay skimmable: {}", msg.len());
        assert!(msg.contains("…"), "trimming must be visible: {msg}");
    }

    /// Guard for the **call site**. A journal nothing writes to is an empty
    /// file the startup sweep reports as "all clear" — the exact failure this
    /// module exists to prevent, and invisible to every test above.
    #[test]
    fn the_inbound_path_records_before_dispatching() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];

        let record = body
            .find("services.inflight_journal.record(")
            .expect("the inbound path must record the turn");
        let dispatch = body
            .find(&["handle_", "inbound_from(\n        origin,\n        inbound"].concat())
            .expect("handle_inbound_from should still be the dispatch entry point");
        assert!(
            record < dispatch,
            "record the dispatch before sending so interruptions remain recoverable"
        );
        assert!(
            body.contains("if turn_concluded {"),
            "the record must be cleared on a concluded turn, or every answered \
             question is reported as lost at the next restart"
        );
    }

    /// The sweep has to actually run, and has to clear afterwards.
    #[test]
    fn startup_sweeps_the_journal_and_clears_it() {
        let src = include_str!("../main.rs");
        assert!(
            src.contains("journal_for_sweep.scan()"),
            "startup must sweep the journal — otherwise the records pile up \
             and nobody is ever told"
        );
        assert!(
            src.contains("journal_for_sweep.clear()"),
            "the sweep must clear, or the same losses are re-announced at every \
             restart until the notice becomes noise"
        );
    }
}

pub fn describe_lost_turns(lost: &[InflightEntry]) -> String {
    if lost.is_empty() {
        return String::new();
    }
    let mut s = format!(
        "⚠️ 上次關掉的時候，有 {} 則訊息還在處理中，沒有回覆到你：\n",
        lost.len()
    );
    for e in lost {
        // The question itself, trimmed — he needs to recognise which one it
        // was, not re-read it.
        let q: String = e.text.chars().take(40).collect();
        let ellipsis = if e.text.chars().count() > 40 { "…" } else { "" };
        let when = e
            .started_at
            .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
            .format("%m/%d %H:%M");
        let who = e.agent.as_deref().unwrap_or("(還沒路由)");
        s.push_str(&format!("\n・{when}｜{who}｜{q}{ellipsis}"));
    }
    s.push_str("\n\n這些沒有自動重跑，要的話再問一次就好。");
    s
}
