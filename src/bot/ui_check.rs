//! Screen self-check: two things that go wrong on the reader's screen without
//! any error, written down so they can be counted.
//!
//! * A collection card that a message **not collected into it** has pushed up
//!   out of the bottom position. (A collected message moves the card itself;
//!   that is the normal case and is not an anomaly.)
//! * A streamed reply whose last version never fully reached the screen: the
//!   last edit and the fallback new message were all refused.
//!
//! Every anomaly is a `kage::ui` warning and one line in
//! `<data_dir>/ui_check/anomalies.jsonl`, so a service restart (a deploy)
//! does not lose it. Once a day at [`SUMMARY_AT`] (Taipei) a one-line count of
//! the last 24 hours is posted to the main agent's topic; a day with nothing
//! to report posts nothing.
//!
//! Which vendor produced the reply does not matter here: every dispatcher's
//! output reaches the screen through the same `StreamPump` (a batch CLI is
//! fed through the default single-chunk stream), so there is no per-vendor
//! behaviour to declare in `vendor.rs`.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::warn;

/// When the daily summary is due, Taipei time.
pub const SUMMARY_AT: (u32, u32) = (7, 0);
/// How far back the summary counts.
pub const SUMMARY_WINDOW: chrono::Duration = chrono::Duration::hours(24);
/// Ledger lines older than this are dropped when the summary runs.
pub const KEEP: chrono::Duration = chrono::Duration::days(7);
/// How often the loop looks at the clock.
pub const TICK: Duration = Duration::from_secs(300);

/// One thing that went wrong on the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Anomaly {
    /// A message that was not collected landed after the collection card.
    CardCovered { chat_id: i64, thread_id: Option<i64>, card_id: i32, latest_id: i32 },
    /// The last version of a streamed reply never fully showed.
    StreamTailLost { message_id: i32, missing_chars: usize },
}

impl Anomaly {
    fn kind(&self) -> &'static str {
        match self {
            Anomaly::CardCovered { .. } => "card_covered",
            Anomaly::StreamTailLost { .. } => "stream_tail_lost",
        }
    }

    fn detail(&self) -> String {
        match self {
            Anomaly::CardCovered { chat_id, thread_id, card_id, latest_id } => format!(
                "chat={chat_id} thread={} card_id={card_id} latest_id={latest_id}",
                thread_id.map_or("-".to_string(), |t| t.to_string())
            ),
            Anomaly::StreamTailLost { message_id, missing_chars } => {
                format!("message_id={message_id} missing_chars={missing_chars}")
            }
        }
    }
}

/// The card is covered when something newer than it is on screen.
pub fn card_covered(card_id: Option<i32>, incoming_id: i32) -> bool {
    matches!(card_id, Some(card) if card < incoming_id)
}

/// One ledger line.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub at: DateTime<Utc>,
    pub kind: String,
    pub detail: String,
}

static LEDGER: OnceLock<PathBuf> = OnceLock::new();

/// `<data_dir>/ui_check/anomalies.jsonl`.
pub fn ledger_path(data_dir: &Path) -> PathBuf {
    data_dir.join("ui_check").join("anomalies.jsonl")
}

/// `<data_dir>/ui_check/last_summary_day`.
pub fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("ui_check").join("last_summary_day")
}

/// Point the process-wide ledger at `data_dir`. Idempotent; until it runs
/// (unit tests) anomalies are only logged.
pub fn install_global(data_dir: &Path) {
    let _ = LEDGER.set(ledger_path(data_dir));
}

/// Serialises appends and the daily prune of the ledger file: a prune that
/// read the file, then wrote it back after an append, would lose that line.
static LEDGER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn ledger_guard() -> std::sync::MutexGuard<'static, ()> {
    LEDGER_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// Log the anomaly and, when a ledger is installed, keep it.
pub fn record(anomaly: &Anomaly) {
    record_at(LEDGER.get().map(PathBuf::as_path), Utc::now(), anomaly);
}

/// [`record`] with the ledger and the time spelled out.
pub fn record_at(ledger: Option<&Path>, now: DateTime<Utc>, anomaly: &Anomaly) {
    warn!(
        target: "kage::ui",
        kind = anomaly.kind(),
        detail = %anomaly.detail(),
        "screen self-check: anomaly"
    );
    let Some(path) = ledger else { return };
    let entry = Entry { at: now, kind: anomaly.kind().to_string(), detail: anomaly.detail() };
    let Ok(line) = serde_json::to_string(&entry) else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    use std::io::Write;
    let _lock = ledger_guard();
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| writeln!(f, "{line}"));
    if let Err(e) = written {
        warn!(target: "kage::ui", "ledger line not written: {e}");
    }
}

/// Every readable ledger line (a broken line is skipped, not fatal).
pub fn read_all(path: &Path) -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// The one-line summary, or `None` when there is nothing to report.
pub fn summary_line(entries: &[Entry], now: DateTime<Utc>) -> Option<String> {
    let from = now - SUMMARY_WINDOW;
    let recent = || entries.iter().filter(|e| e.at > from && e.at <= now);
    let covered = recent().filter(|e| e.kind == "card_covered").count();
    let tail = recent().filter(|e| e.kind == "stream_tail_lost").count();
    if covered == 0 && tail == 0 {
        return None;
    }
    let mut parts = Vec::new();
    if covered > 0 {
        parts.push(format!("收集卡片被蓋過 {covered} 次"));
    }
    if tail > 0 {
        parts.push(format!("回覆最後一版沒完整送到 {tail} 次"));
    }
    Some(format!("🔎 畫面自我檢查（過去 24 小時）：{}。", parts.join("、")))
}

/// Posts a line into the main agent's topic.
/// Resolves to whether the line was actually sent.
pub type Poster = Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

fn summary_time() -> NaiveTime {
    NaiveTime::from_hms_opt(SUMMARY_AT.0, SUMMARY_AT.1, 0).expect("valid time")
}

fn read_last_day(path: &Path) -> Option<NaiveDate> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Drop ledger lines older than [`KEEP`]. Reads and rewrites under the same
/// lock as [`record_at`], so an anomaly recorded meanwhile is not lost.
pub fn prune(ledger: &Path, now: DateTime<Utc>) {
    let _lock = ledger_guard();
    let entries = read_all(ledger);
    let kept: Vec<&Entry> = entries.iter().filter(|e| e.at > now - KEEP).collect();
    if kept.len() != entries.len() {
        let body: String =
            kept.iter().filter_map(|e| serde_json::to_string(e).ok()).map(|l| l + "\n").collect();
        // Written beside the ledger and renamed over it: a crash in the
        // middle leaves the old file whole, never a truncated one.
        let tmp = ledger.with_extension("jsonl.tmp");
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, ledger);
        }
    }
}

/// One look at the clock: when today's summary is due, count the ledger and
/// post the line if there is one. The day is marked done only once the line
/// was sent (or there was nothing to send): a failed post is tried again on
/// the next tick, and a restart after a success cannot repeat it.
pub async fn wake(data_dir: &Path, now: DateTime<Utc>, post: &Poster) {
    let tz = crate::cron::taipei_offset();
    let state = state_path(data_dir);
    if !crate::calendar::digest_due(now, summary_time(), read_last_day(&state), &tz) {
        return;
    }
    let today = now.with_timezone(&tz).date_naive();
    let ledger = ledger_path(data_dir);
    let line = {
        let _lock = ledger_guard();
        summary_line(&read_all(&ledger), now)
    };
    if let Some(line) = line {
        if !post(line).await {
            warn!(target: "kage::ui", "summary not sent; will try again");
            return;
        }
    }
    if let Some(dir) = state.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&state, today.to_string()) {
        warn!(target: "kage::ui", "summary day not recorded: {e}");
    }
    prune(&ledger, now);
}

/// Forever: look at the clock every [`TICK`].
pub async fn run(data_dir: PathBuf, post: Poster) {
    loop {
        wake(&data_dir, Utc::now(), &post).await;
        tokio::time::sleep(TICK).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn covered() -> Anomaly {
        Anomaly::CardCovered { chat_id: -1001, thread_id: Some(7_i64), card_id: 10, latest_id: 12 }
    }

    fn tail() -> Anomaly {
        Anomaly::StreamTailLost { message_id: 55, missing_chars: 9 }
    }

    #[test]
    fn a_card_is_covered_only_by_a_newer_message() {
        assert!(card_covered(Some(10), 11));
        assert!(!card_covered(Some(10), 10));
        assert!(!card_covered(Some(10), 9));
        assert!(!card_covered(None, 11), "no card, nothing to cover");
    }

    #[test]
    fn recorded_anomalies_come_back_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = ledger_path(dir.path());
        record_at(Some(&path), at("2026-11-30T01:00:00Z"), &covered());
        record_at(Some(&path), at("2026-11-30T02:00:00Z"), &tail());
        // A fresh read, as a restarted process would do.
        let entries = read_all(&path);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, "card_covered");
        assert!(entries[1].detail.contains("message_id=55 missing_chars=9"));
    }

    #[test]
    fn no_anomaly_means_no_summary() {
        assert_eq!(summary_line(&[], at("2026-11-30T23:00:00Z")), None);
        let old = Entry { at: at("2026-11-28T00:00:00Z"), kind: "card_covered".into(), detail: String::new() };
        assert_eq!(summary_line(&[old], at("2026-11-30T23:00:00Z")), None, "older than 24 hours");
    }

    #[test]
    fn the_summary_is_one_line_with_a_count_per_kind() {
        let now = at("2026-11-30T23:00:00Z");
        let e = |kind: &str| Entry { at: at("2026-11-30T20:00:00Z"), kind: kind.into(), detail: String::new() };
        let line = summary_line(&[e("card_covered"), e("card_covered"), e("stream_tail_lost")], now).unwrap();
        assert!(!line.contains('\n'));
        assert!(line.contains("收集卡片被蓋過 2 次"), "{line}");
        assert!(line.contains("回覆最後一版沒完整送到 1 次"), "{line}");
    }

    fn poster(out: &Arc<Mutex<Vec<String>>>) -> Poster {
        let out = out.clone();
        Arc::new(move |text| {
            let out = out.clone();
            Box::pin(async move {
                out.lock().unwrap().push(text);
                true
            })
        })
    }

    // 07:00 Taipei is 23:00 UTC the day before.
    #[tokio::test]
    async fn the_morning_summary_is_posted_once_when_something_happened() {
        let dir = tempfile::tempdir().unwrap();
        record_at(Some(&ledger_path(dir.path())), at("2026-11-30T10:00:00Z"), &covered());
        let out = Arc::new(Mutex::new(Vec::new()));
        let post = poster(&out);
        wake(dir.path(), at("2026-11-30T22:59:00Z"), &post).await;
        assert!(out.lock().unwrap().is_empty(), "06:59 is early");
        wake(dir.path(), at("2026-11-30T23:00:00Z"), &post).await;
        wake(dir.path(), at("2026-11-30T23:05:00Z"), &post).await;
        assert_eq!(out.lock().unwrap().len(), 1, "once a day");
        assert!(out.lock().unwrap()[0].contains("收集卡片被蓋過 1 次"));
    }

    #[tokio::test]
    async fn a_quiet_day_posts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let out = Arc::new(Mutex::new(Vec::new()));
        wake(dir.path(), at("2026-11-30T23:30:00Z"), &poster(&out)).await;
        assert!(out.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_restart_after_the_summary_does_not_post_it_again() {
        let dir = tempfile::tempdir().unwrap();
        record_at(Some(&ledger_path(dir.path())), at("2026-11-30T10:00:00Z"), &tail());
        let out = Arc::new(Mutex::new(Vec::new()));
        wake(dir.path(), at("2026-11-30T23:00:00Z"), &poster(&out)).await;
        // New process, same data dir.
        wake(dir.path(), at("2026-11-30T23:10:00Z"), &poster(&out)).await;
        assert_eq!(out.lock().unwrap().len(), 1);
        // Next morning, an anomaly from the night is counted.
        record_at(Some(&ledger_path(dir.path())), at("2026-12-01T05:00:00Z"), &covered());
        wake(dir.path(), at("2026-12-01T23:00:00Z"), &poster(&out)).await;
        assert_eq!(out.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn old_ledger_lines_are_dropped_when_the_summary_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = ledger_path(dir.path());
        record_at(Some(&path), at("2026-11-10T00:00:00Z"), &covered());
        record_at(Some(&path), at("2026-11-30T10:00:00Z"), &covered());
        let out = Arc::new(Mutex::new(Vec::new()));
        wake(dir.path(), at("2026-11-30T23:00:00Z"), &poster(&out)).await;
        assert_eq!(read_all(&path).len(), 1);
    }

    #[tokio::test]
    async fn a_failed_post_is_retried_and_not_marked_done() {
        let dir = tempfile::tempdir().unwrap();
        record_at(Some(&ledger_path(dir.path())), at("2026-11-30T10:00:00Z"), &covered());
        let fail: Poster = Arc::new(|_| Box::pin(async { false }));
        wake(dir.path(), at("2026-11-30T23:00:00Z"), &fail).await;
        assert!(read_last_day(&state_path(dir.path())).is_none(), "not marked after a failed post");
        let out = Arc::new(Mutex::new(Vec::new()));
        wake(dir.path(), at("2026-11-30T23:05:00Z"), &poster(&out)).await;
        assert_eq!(out.lock().unwrap().len(), 1, "sent on the next tick");
    }

    #[test]
    fn pruning_and_recording_share_the_ledger_lock() {
        let code = production(include_str!("ui_check.rs"));
        for f in ["pub fn prune(", "pub fn record_at("] {
            let at = code.find(f).unwrap();
            let body = &code[at..at + 700];
            assert!(body.contains("ledger_guard()"), "{f} must hold the ledger lock");
        }
    }

    #[test]
    fn a_line_recorded_while_pruning_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = ledger_path(dir.path());
        record_at(Some(&path), at("2026-11-10T00:00:00Z"), &covered());
        let p2 = path.clone();
        let h = std::thread::spawn(move || {
            for i in 0..200 {
                record_at(Some(&p2), at("2026-11-30T10:00:00Z") + chrono::Duration::seconds(i), &tail());
            }
        });
        for _ in 0..50 {
            prune(&path, at("2026-11-30T23:00:00Z"));
        }
        h.join().unwrap();
        prune(&path, at("2026-11-30T23:00:00Z"));
        assert_eq!(read_all(&path).len(), 200);
    }

    /// A message refused at the cap moves the card itself (under the move
    /// lock), so the card is never left covered there: the intake must not
    /// leave that arm without the re-post.
    #[test]
    fn messages_refused_at_the_cap_repost_the_card() {
        let code = production(include_str!("teloxide_runner.rs"));
        let cap = ["Collected::Held", "AtCap { count } => {"].concat();
        let repost = ["refresh_multimsg_", "card("].concat();
        let mut sites = 0;
        for (pos, _) in code.match_indices(&cap) {
            let tail = &code[pos..];
            let end = tail.find("return Ok(());").unwrap_or(tail.len());
            let arm = &tail[..end];
            assert!(arm.contains(&repost), "cap arm must re-post the card: {arm}");
            sites += 1;
        }
        assert_eq!(sites, 2, "single-message and album intake");
    }

    /// The ledger is replaced by rename, never truncated in place.
    #[test]
    fn the_prune_replaces_the_ledger_by_rename() {
        let code = production(include_str!("ui_check.rs"));
        let at = code.find("pub fn prune(").unwrap();
        let body = &code[at..at + 900];
        assert!(body.contains("std::fs::rename("), "{body}");
        assert!(!body.contains("fs::write(ledger"), "{body}");
    }


    fn production(src: &str) -> String {
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        body.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
    }

    /// Wired in: startup installs the ledger and runs the loop, posting into
    /// the main agent's topic.
    #[test]
    fn startup_installs_the_ledger_and_runs_the_summary_loop() {
        let main = production(include_str!("../main.rs"));
        let install = ["ui_check::", "install_global(&"].concat();
        let run = ["ui_check::", "run("].concat();
        let from = main.find(&install).expect("nothing installs the ui ledger");
        let to = main.find(&run).expect("nothing runs the summary loop");
        assert!(from < to);
        let sent = [".post_notice_checked(&agent, &text)", ".await"].concat();
        assert!(
            main[from..to].contains(&sent),
            "summary must be sent to the main agent's topic and its result returned"
        );
    }

    /// Both intake paths (single message, album) check the card when a message
    /// is NOT collected, and a collected message never records an anomaly.
    #[test]
    fn uncollected_messages_check_the_card_and_collected_ones_do_not() {
        let code = production(include_str!("teloxide_runner.rs"));
        let call = ["check_card_", "covered("].concat();
        let pass = ["Collected::Pass", "Through =>"].concat();
        let mut sites = 0;
        for (pos, _) in code.match_indices(&pass) {
            let line = code[pos..].lines().next().unwrap();
            assert!(line.contains(&call), "PassThrough arm must check the card: {line}");
            sites += 1;
        }
        assert_eq!(sites, 2, "single-message and album intake");
        let held = ["Collected::Held", " { count } => {"].concat();
        let mut held_sites = 0;
        for (pos, _) in code.match_indices(&held) {
            let tail = &code[pos..];
            let end = tail[held.len()..].find("Collected::").map(|i| i + held.len()).unwrap_or(tail.len());
            assert!(!tail[..end].contains(&call), "a collected message is not an anomaly: {}", &tail[..end]);
            assert!(!tail[..end].contains("ui_check::"), "{}", &tail[..end]);
            held_sites += 1;
        }
        assert_eq!(held_sites, 2);
        // The check records and moves the card back.
        let def = code.find(&["fn check_card_", "covered("].concat()).expect("definition");
        let body = &code[def..def + 900];
        let rec = ["ui_check::", "record("].concat();
        let mv = ["schedule_multimsg_", "card_bottom("].concat();
        assert!(body.contains(&rec) && body.contains(&mv), "{body}");
        assert!(body.find(&rec).unwrap() < body.find(&mv).unwrap());
    }

    #[test]
    fn the_summary_is_due_at_seven_taipei() {
        assert_eq!(SUMMARY_AT, (7, 0));
    }
}
