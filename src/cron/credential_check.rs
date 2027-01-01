//! Nightly: mark new messages that look like they carry a credential.
//!
//! Mark-only. The conversation log is the record of what was said and is kept
//! and committed as before; this puts one line in the nightly report so a
//! person can decide whether the value needs replacing. The fixed key shapes
//! are checked here without a model; everything else is put to the judge
//! ([`crate::judge::credentials`]). When the judge cannot be asked, the fixed
//! shapes are still marked and the report says how many messages went unread.
//!
//! The check keeps its own place in the conversation log ([`Fresh`]) and
//! moves it only after a night's check has finished, so a run that is cut
//! short — a restart while the model is being asked — reads the same
//! messages again instead of losing them. What a finished check found is
//! saved with the place and carried by every night's report until one has
//! been delivered ([`reported`]): the report is sent at the end of the whole
//! run, and a run cut short before that must not lose the finding either.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use super::maintenance::{secret_content, truncate};
use crate::config::DispatcherKind;
use crate::judge::credentials;
use crate::kokoro::repo_files;

/// The dispatcher whose tool-free call does the judging.
pub(super) const DISPATCHER: DispatcherKind = DispatcherKind::Claude;

/// Characters of a message put to the judge as one item.
const PIECE_CHARS: usize = 600;
/// Items one message may take; what lies beyond is not read.
const PIECES_PER_MESSAGE: usize = 3;
/// Items one agent may put to the judge in one night. A first run reads the
/// whole live log; the newest messages are read first and the rest counted.
pub(super) const MAX_PIECES: usize = 200;
/// Times of marked messages the report lists before "等".
const TIMES_SHOWN: usize = 5;

/// How far back the first check of an agent looks. Without a saved place the
/// whole live log would be new; the first night reads one day of it.
const FIRST_NIGHT_HOURS: i64 = 24;

/// One message a person sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Spoken {
    pub(super) at: DateTime<Utc>,
    pub(super) text: String,
}

/// Where the last finished check stopped reading.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Place {
    /// The log file and the byte after the last row read. A rotated log is a
    /// new file, and then [`Place::newest`] decides instead.
    at: Option<(u64, u64, u64)>,
    /// Time of the newest row read; on the first night, where to start.
    newest: Option<DateTime<Utc>>,
    /// Report lines of finished checks that no delivered report has carried.
    #[serde(default)]
    unreported: Vec<String>,
}

/// Undelivered report lines kept; older ones are dropped first.
const UNREPORTED_KEPT: usize = 7;

fn state_file(data_dir: &Path, agent: &str) -> PathBuf {
    // An agent name with a path separator still lands inside the folder.
    let name = agent.replace('%', "%25").replace('/', "%2F").replace('\0', "%00");
    data_dir.join("credential-check").join(format!("{name}.json"))
}

fn load(file: &Path) -> io::Result<Place> {
    match std::fs::read(file) {
        // An unreadable record is a first night, not a reason to stop.
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Place::default()),
        Err(e) => Err(e),
    }
}

fn save(file: &Path, place: &Place) -> io::Result<()> {
    let dir = file.parent().expect("state folder");
    std::fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(temp.as_file_mut(), place)?;
    temp.persist(file)?;
    Ok(())
}

/// The report line for findings still owed from undelivered reports, for a
/// night the check does not run (the agent is in a conversation). Empty when
/// nothing is owed. Reads only.
pub(super) fn owed(data_dir: &Path, agent: &str) -> String {
    let earlier = load(&state_file(data_dir, agent)).map(|place| place.unreported.join("｜")).unwrap_or_default();
    if earlier.is_empty() { String::new() } else { owed_line(&earlier) }
}

fn owed_line(earlier: &str) -> String {
    format!("先前報告沒送到的：{earlier}")
}

/// A report with `delivered` as this agent's line has gone out: the kept
/// lines it carried are let go. A line it did not carry stays — the night
/// the log could not be read, the report says only that.
pub(super) fn reported(data_dir: &Path, agent: &str, delivered: &str) -> io::Result<()> {
    let file = state_file(data_dir, agent);
    let mut place = load(&file)?;
    let kept = place.unreported.len();
    place.unreported.retain(|line| !delivered.contains(line.as_str()));
    if place.unreported.len() == kept {
        return Ok(());
    }
    save(&file, &place)
}

#[derive(Debug, Deserialize)]
struct Row {
    ts: DateTime<Utc>,
    role: String,
    #[serde(default)]
    text: String,
}

/// The messages people sent since the last finished check, oldest first, and
/// the place to save once tonight's check is done.
pub(super) struct Fresh {
    pub(super) spoken: Vec<Spoken>,
    file: PathBuf,
    next: Place,
}

impl Fresh {
    /// Read the rows after the saved place. The place itself is not moved
    /// here; only a first night's starting time is written down, so a first
    /// check that is cut short and run again later starts where it did.
    pub(super) fn read(data_dir: &Path, agent: &str, repo: &Path, now: DateTime<Utc>) -> io::Result<Self> {
        let file = state_file(data_dir, agent);
        let mut saved = load(&file)?;
        if saved.at.is_none() && saved.newest.is_none() {
            saved.newest = Some(now - TimeDelta::hours(FIRST_NIGHT_HOURS));
            save(&file, &saved)?;
        }
        let mut fresh = Self { spoken: Vec::new(), file, next: saved.clone() };
        let log = match File::open(repo_files::CONVERSATION_LOG.path(repo)) {
            Ok(log) => log,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(fresh),
            Err(e) => return Err(e),
        };
        let meta = log.metadata()?;
        let same_file = saved.at.filter(|(dev, ino, offset)| (*dev, *ino) == (meta.dev(), meta.ino()) && *offset <= meta.len());
        let mut offset = same_file.map_or(0, |(_, _, offset)| offset);
        // In the same file everything after the offset is new. In another
        // file (first night, or the log was rotated) time decides.
        let after = match same_file {
            Some(_) => None,
            None => saved.newest,
        };
        let mut reader = BufReader::new(log);
        reader.seek(SeekFrom::Start(offset))?;
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line)?;
            // A row still being written is left for the next night.
            if read == 0 || !line.ends_with(b"\n") {
                break;
            }
            offset += read as u64;
            let Ok(row) = serde_json::from_slice::<Row>(&line) else { continue };
            if after.is_some_and(|after| row.ts <= after) {
                continue;
            }
            fresh.next.newest = fresh.next.newest.max(Some(row.ts));
            if row.role == "user" && !row.text.trim().is_empty() {
                fresh.spoken.push(Spoken { at: row.ts, text: row.text });
            }
        }
        fresh.next.at = Some((meta.dev(), meta.ino(), offset));
        Ok(fresh)
    }

    /// Tonight's check is finished: the next one starts after these rows,
    /// and `tonight` (its report line, if it found anything) is kept until a
    /// report has been delivered. Returns the line for tonight's report —
    /// tonight's finding and any earlier ones still undelivered — and whether
    /// the record was written.
    pub(super) fn done(mut self, tonight: Option<String>) -> (String, io::Result<()>) {
        let earlier = self.next.unreported.join("｜");
        let note = match (&tonight, earlier.is_empty()) {
            (Some(tonight), true) => tonight.clone(),
            (Some(tonight), false) => format!("{tonight}；{}", owed_line(&earlier)),
            (None, true) => String::new(),
            (None, false) => owed_line(&earlier),
        };
        self.next.unreported.extend(tonight);
        let excess = self.next.unreported.len().saturating_sub(UNREPORTED_KEPT);
        self.next.unreported.drain(..excess);
        (note, save(&self.file, &self.next))
    }
}

/// What the check found worth a line in the report.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Outcome {
    /// The report line: counts and times only, never message text or the
    /// model's reasons — either could repeat the value.
    pub(super) note: String,
    /// The same counts for the audit log.
    pub(super) detail: serde_json::Value,
}

/// A message cut into the items the judge reads.
fn pieces(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(PIECE_CHARS).take(PIECES_PER_MESSAGE).map(|c| c.iter().collect()).collect()
}

/// Check `spoken` (oldest first) and say what the report should carry; `None`
/// when nothing was marked and nothing went unread.
pub(super) async fn run(kind: DispatcherKind, binary: &Path, agent: &str, spoken: &[Spoken]) -> Option<Outcome> {
    // Fixed shapes first, on the whole message: no model needed, and a
    // message already marked is not sent anywhere.
    let mut marked: Vec<usize> = Vec::new();
    let mut by_shape = 0usize;
    let mut asked: Vec<(usize, String)> = Vec::new();
    let mut over_limit = 0usize;
    // Newest first, so a night with more than the limit reads the latest.
    for (i, message) in spoken.iter().enumerate().rev() {
        if secret_content(message.text.as_bytes()) {
            marked.push(i);
            by_shape += 1;
            continue;
        }
        let parts = pieces(&message.text);
        if asked.len() + parts.len() > MAX_PIECES {
            over_limit += 1;
            continue;
        }
        asked.extend(parts.into_iter().map(|p| (i, p)));
    }
    let items: Vec<&str> = asked.iter().map(|(_, p)| p.as_str()).collect();
    let found = credentials::flag(kind, binary, agent, &items).await;
    for at in &found.flagged {
        marked.push(asked[*at].0);
    }
    marked.sort_unstable();
    marked.dedup();
    let mut unread: Vec<usize> = found.unanswered.iter().map(|at| asked[*at].0).filter(|i| !marked.contains(i)).collect();
    unread.sort_unstable();
    unread.dedup();

    let mut parts: Vec<String> = Vec::new();
    if !marked.is_empty() {
        let tz = super::taipei_offset();
        let mut times: Vec<String> = marked
            .iter()
            .take(TIMES_SHOWN)
            .map(|i| spoken[*i].at.with_timezone(&tz).format("%m/%d %H:%M").to_string())
            .collect();
        if marked.len() > TIMES_SHOWN {
            times.push("等".into());
        }
        parts.push(format!(
            "{} 則新訊息看起來有帳密或金鑰（{}）；只標記、沒有擋，對話紀錄照常保存，請看要不要換掉",
            marked.len(),
            times.join("、")
        ));
    }
    if !unread.is_empty() {
        let why = match &found.stopped {
            Some(e) => format!("判斷沒跑成：{}", truncate(&e.to_string(), 120)),
            None => "模型沒有回這幾則".to_string(),
        };
        parts.push(format!("{} 則沒檢查（{why}）", unread.len()));
    }
    if over_limit > 0 {
        parts.push(format!("{over_limit} 則較舊的沒檢查（超過每晚上限）"));
    }
    if parts.is_empty() {
        return None;
    }
    Some(Outcome {
        note: parts.join("；"),
        detail: serde_json::json!({
            "messages": spoken.len(),
            "asked": items.len(),
            "marked": marked.len(),
            "marked_by_shape": by_shape,
            "unread": unread.len(),
            "over_limit": over_limit,
            "stopped": found.stopped.as_ref().map(|e| truncate(&e.to_string(), 200)),
        }),
    })
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    /// Marks every item with `swordfish` in it; fails a call with `boom`;
    /// leaves out items with `skip`. Writes each prompt it got to `asked/`.
    fn cli(dir: &Path) -> std::path::PathBuf {
        std::fs::create_dir_all(dir.join("asked")).unwrap();
        crate::judge::installed_cli(
            dir,
            &format!(
                r#"#!/usr/bin/env python3
import sys,json,re,os,time
sent=sys.stdin.read()
open(os.path.join({asked:?}, str(time.time_ns())), 'w').write(sent)
if 'boom' in sent:
    sys.exit(3)
out=[]
for m in re.finditer(r'### (\d+)\n(.*?)\n\n', sent, re.S):
    if 'skip' in m.group(2): continue
    out.append('%s|%d|%s' % (m.group(1), 'swordfish' in m.group(2), m.group(2)[:20]))
print(json.dumps({{'result':'\n'.join(out),'is_error':False}}))
"#,
                asked = dir.join("asked").to_string_lossy()
            ),
        )
    }

    fn asked(dir: &Path) -> Vec<String> {
        let mut files: Vec<_> = std::fs::read_dir(dir.join("asked")).unwrap().map(|e| e.unwrap().path()).collect();
        files.sort();
        files.iter().map(|f| std::fs::read_to_string(f).unwrap()).collect()
    }

    fn log_row(at: DateTime<Utc>, role: &str, text: &str) -> String {
        format!("{}\n", serde_json::json!({ "ts": at.to_rfc3339(), "role": role, "text": text }))
    }

    fn texts(fresh: &Fresh) -> Vec<&str> {
        fresh.spoken.iter().map(|s| s.text.as_str()).collect()
    }

    /// The place moves when a check is finished, not when the rows are read:
    /// a run cut short reads the same messages again.
    #[test]
    fn messages_are_new_until_a_check_is_finished() {
        let (data, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let now = Utc.with_ymd_and_hms(2026, 3, 2, 0, 0, 0).unwrap();
        let log = repo_files::CONVERSATION_LOG.path(repo.path());
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let at = |minutes| now - TimeDelta::minutes(minutes);
        let rows = [
            log_row(at(90), "user", "第一則"),
            log_row(at(80), "agent", "回覆"),
            log_row(at(70), "user", "   "),
            log_row(at(60), "user", "第二則"),
        ];
        std::fs::write(&log, rows.concat() + "{\"ts\":\"寫到一半").unwrap();

        let cut_short = Fresh::read(data.path(), "main", repo.path(), now).unwrap();
        assert_eq!(texts(&cut_short), ["第一則", "第二則"]);
        drop(cut_short);
        let fresh = Fresh::read(data.path(), "main", repo.path(), now).unwrap();
        assert_eq!(texts(&fresh), ["第一則", "第二則"], "nothing was finished, nothing moved");
        assert_eq!(fresh.done(None).0, "");
        assert!(Fresh::read(data.path(), "main", repo.path(), now).unwrap().spoken.is_empty());
        let saved = std::fs::read_to_string(data.path().join("credential-check/main.json")).unwrap();
        assert!(!saved.contains("第一則"), "the record holds a place, not messages: {saved}");

        // The half-written row is finished and another follows.
        std::fs::write(&log, rows.concat() + &log_row(at(50), "user", "第三則") + &log_row(at(40), "user", "第四則")).unwrap();
        let fresh = Fresh::read(data.path(), "main", repo.path(), now).unwrap();
        assert_eq!(texts(&fresh), ["第三則", "第四則"]);
        // Another agent has its own place.
        assert_eq!(texts(&Fresh::read(data.path(), "other", repo.path(), now).unwrap()).len(), 4);
    }

    /// Rotation leaves a new file holding the last rows of the old one; only
    /// rows newer than the newest one already read are new.
    #[test]
    fn after_the_log_is_rotated_time_decides_what_is_new() {
        let (data, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let now = Utc.with_ymd_and_hms(2026, 3, 2, 0, 0, 0).unwrap();
        let log = repo_files::CONVERSATION_LOG.path(repo.path());
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let at = |minutes| now - TimeDelta::minutes(minutes);
        std::fs::write(&log, log_row(at(30), "user", "舊的一") + &log_row(at(20), "user", "舊的二")).unwrap();
        Fresh::read(data.path(), "main", repo.path(), now).unwrap().done(None).1.unwrap();

        let rotated = log.with_extension("new");
        std::fs::write(&rotated, log_row(at(20), "user", "舊的二") + &log_row(at(10), "user", "新的")).unwrap();
        std::fs::rename(&rotated, &log).unwrap();
        let fresh = Fresh::read(data.path(), "main", repo.path(), now).unwrap();
        assert_eq!(texts(&fresh), ["新的"]);
    }

    /// With no saved place the whole live log would be new; the first night
    /// reads the last day of it. A record that cannot be read is a first night.
    #[test]
    fn the_first_night_reads_one_day_back() {
        let (data, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let now = Utc.with_ymd_and_hms(2026, 3, 2, 0, 0, 0).unwrap();
        assert!(Fresh::read(data.path(), "main", repo.path(), now).unwrap().spoken.is_empty(), "no log yet");
        let log = repo_files::CONVERSATION_LOG.path(repo.path());
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let rows = log_row(now - TimeDelta::hours(30), "user", "前天") + &log_row(now - TimeDelta::hours(23), "user", "昨天");
        std::fs::write(&log, rows).unwrap();
        assert_eq!(texts(&Fresh::read(data.path(), "main", repo.path(), now).unwrap()), ["昨天"]);
        std::fs::create_dir_all(data.path().join("credential-check")).unwrap();
        std::fs::write(data.path().join("credential-check/main.json"), "not json").unwrap();
        assert_eq!(texts(&Fresh::read(data.path(), "main", repo.path(), now).unwrap()), ["昨天"]);
        // A name with a separator stays inside the folder.
        Fresh::read(data.path(), "a/b", repo.path(), now).unwrap().done(None).1.unwrap();
        assert!(data.path().join("credential-check/a%2Fb.json").is_file());
    }

    /// A first check that is cut short and run again hours later starts at
    /// the time the first attempt started from, not a day before the retry.
    #[test]
    fn a_first_night_run_again_later_starts_where_the_first_attempt_did() {
        let (data, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let now = Utc.with_ymd_and_hms(2026, 3, 2, 0, 0, 0).unwrap();
        let log = repo_files::CONVERSATION_LOG.path(repo.path());
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, log_row(now - TimeDelta::hours(23), "user", "快滿一天的")).unwrap();
        assert_eq!(texts(&Fresh::read(data.path(), "main", repo.path(), now).unwrap()), ["快滿一天的"]);
        let later = now + TimeDelta::hours(2);
        assert_eq!(texts(&Fresh::read(data.path(), "main", repo.path(), later).unwrap()), ["快滿一天的"]);
    }

    /// What a finished check found rides on every report until one has been
    /// delivered; the newest seven are kept.
    #[test]
    fn a_finding_is_carried_until_a_report_is_delivered() {
        let (data, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let now = Utc.with_ymd_and_hms(2026, 3, 2, 0, 0, 0).unwrap();
        let night = |tonight: Option<&str>| {
            let (note, saved) = Fresh::read(data.path(), "main", repo.path(), now).unwrap().done(tonight.map(str::to_string));
            saved.unwrap();
            note
        };
        assert_eq!(night(None), "");
        assert_eq!(owed(data.path(), "main"), "");
        assert_eq!(night(Some("甲")), "甲");
        assert_eq!(owed(data.path(), "main"), "先前報告沒送到的：甲");
        assert_eq!(owed(data.path(), "other"), "");
        assert_eq!(night(None), "先前報告沒送到的：甲");
        assert_eq!(night(Some("乙")), "乙；先前報告沒送到的：甲");
        reported(data.path(), "other", "先前報告沒送到的：甲｜乙").unwrap();
        assert_eq!(night(None), "先前報告沒送到的：甲｜乙", "another agent's delivery lets nothing go here");
        reported(data.path(), "main", "今晚沒檢查：讀不到新訊息").unwrap();
        assert_eq!(night(None), "先前報告沒送到的：甲｜乙", "a report that did not carry them lets nothing go");
        reported(data.path(), "main", "丙；先前報告沒送到的：甲").unwrap();
        assert_eq!(night(None), "先前報告沒送到的：乙", "only what the report carried is let go");
        reported(data.path(), "main", "先前報告沒送到的：乙").unwrap();
        assert_eq!(night(None), "");
        for n in 0..UNREPORTED_KEPT + 2 {
            night(Some(&format!("第{n}晚")));
        }
        let carried = night(None);
        assert!(!carried.contains("第0晚") && !carried.contains("第1晚") && carried.contains("第2晚"), "{carried}");
        assert_eq!(carried.matches('｜').count(), UNREPORTED_KEPT - 1, "{carried}");
    }

    fn said(minute: u32, text: &str) -> Spoken {
        Spoken { at: Utc.with_ymd_and_hms(2026, 3, 1, 4, minute, 0).unwrap(), text: text.to_string() }
    }

    fn shaped_key() -> String {
        ["gh", "p_", &"a1".repeat(18)].concat()
    }

    #[tokio::test]
    async fn a_quiet_night_says_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let bin = cli(dir.path());
        assert_eq!(run(DISPATCHER, &bin, "main", &[]).await, None);
        assert!(asked(dir.path()).is_empty(), "no message, no call");
        assert_eq!(run(DISPATCHER, &bin, "main", &[said(1, "晚餐吃什麼"), said(2, "明天幾點出門")]).await, None);
        assert_eq!(asked(dir.path()).len(), 1);
    }

    #[tokio::test]
    async fn marked_messages_are_counted_with_their_times_and_never_quoted() {
        let dir = tempfile::tempdir().unwrap();
        let bin = cli(dir.path());
        let key = shaped_key();
        let long = format!("{}swordfish 在第二段", "長".repeat(PIECE_CHARS));
        let spoken = [
            said(1, "晚餐吃什麼"),
            said(2, "路由器密碼是 swordfish"),
            said(3, &format!("金鑰{key}先放這")),
            said(4, &long),
        ];
        let out = run(DISPATCHER, &bin, "main", &spoken).await.expect("something was marked");
        assert_eq!(
            out.note,
            "3 則新訊息看起來有帳密或金鑰（03/01 12:02、03/01 12:03、03/01 12:04）；只標記、沒有擋，對話紀錄照常保存，請看要不要換掉"
        );
        assert!(!out.note.contains("swordfish") && !out.note.contains(&key));
        assert_eq!(out.detail["marked"], 3);
        assert_eq!(out.detail["marked_by_shape"], 1);
        assert_eq!(out.detail["asked"], 4);
        assert_eq!(out.detail["messages"], 4);
        // A message a fixed shape already marked is not sent to the model.
        let sent = asked(dir.path()).concat();
        assert!(!sent.contains(&key) && sent.contains("路由器密碼"), "{sent}");
    }

    #[tokio::test]
    async fn when_the_judge_cannot_be_asked_fixed_shapes_are_still_marked_and_the_rest_counted() {
        let dir = tempfile::tempdir().unwrap();
        let bin = cli(dir.path());
        let spoken = [said(1, &shaped_key()), said(2, "boom"), said(3, "一般訊息")];
        let out = run(DISPATCHER, &bin, "main", &spoken).await.unwrap();
        assert!(out.note.starts_with("1 則新訊息看起來有帳密或金鑰（03/01 12:01）"), "{}", out.note);
        assert!(out.note.ends_with("；2 則沒檢查（判斷沒跑成：exited exit status: 3）"), "{}", out.note);
        assert_eq!(out.detail["unread"], 2);
        assert_eq!(out.detail["stopped"], "exited exit status: 3");

        // A dispatcher kind with no tool-free call: same shape, its reason.
        let out = run(DispatcherKind::Gemini, &bin, "main", &spoken[2..]).await.unwrap();
        assert!(out.note.starts_with("1 則沒檢查（判斷沒跑成："), "{}", out.note);
    }

    #[tokio::test]
    async fn a_skipped_item_is_reported_as_unread_not_as_clean() {
        let dir = tempfile::tempdir().unwrap();
        let bin = cli(dir.path());
        let out = run(DISPATCHER, &bin, "main", &[said(1, "skip 這則"), said(2, "一般訊息")]).await.unwrap();
        assert_eq!(out.note, "1 則沒檢查（模型沒有回這幾則）");
    }

    #[tokio::test]
    async fn past_the_nightly_limit_the_newest_are_read_and_the_older_counted() {
        let dir = tempfile::tempdir().unwrap();
        let bin = cli(dir.path());
        let mut spoken: Vec<Spoken> = (0..MAX_PIECES + 7).map(|i| said((i % 60) as u32, &format!("訊息 {i}"))).collect();
        spoken[0].text = "最舊的一則 swordfish".into();
        let last = spoken.len() - 1;
        spoken[last].text = "最新的一則 swordfish".into();
        let out = run(DISPATCHER, &bin, "main", &spoken).await.unwrap();
        assert!(out.note.starts_with("1 則新訊息看起來有帳密或金鑰（"), "{}", out.note);
        assert!(out.note.ends_with("；7 則較舊的沒檢查（超過每晚上限）"), "{}", out.note);
        assert_eq!(out.detail["asked"], MAX_PIECES);
    }

    /// The report lists the first five times; a sixth marked message adds
    /// "等" and the count still says how many there are.
    #[tokio::test]
    async fn the_report_lists_five_times_and_then_says_there_are_more() {
        let dir = tempfile::tempdir().unwrap();
        let bin = cli(dir.path());
        let spoken: Vec<Spoken> = (1..=6).map(|m| said(m, "密碼 swordfish")).collect();
        let five = run(DISPATCHER, &bin, "main", &spoken[..5]).await.unwrap();
        assert!(
            five.note.starts_with("5 則新訊息看起來有帳密或金鑰（03/01 12:01、03/01 12:02、03/01 12:03、03/01 12:04、03/01 12:05）；"),
            "{}",
            five.note
        );
        let six = run(DISPATCHER, &bin, "main", &spoken).await.unwrap();
        assert!(
            six.note.starts_with("6 則新訊息看起來有帳密或金鑰（03/01 12:01、03/01 12:02、03/01 12:03、03/01 12:04、03/01 12:05、等）；"),
            "{}",
            six.note
        );
    }

    /// A long message with one part marked and another left unanswered is a
    /// marked message, not also an unread one.
    #[tokio::test]
    async fn a_message_marked_in_one_part_is_not_also_counted_as_unread() {
        let dir = tempfile::tempdir().unwrap();
        let bin = cli(dir.path());
        let text = format!("{}{}", format!("swordfish{}", "長".repeat(PIECE_CHARS - 9)), "skip 第二段沒回");
        let out = run(DISPATCHER, &bin, "main", &[said(1, &text)]).await.unwrap();
        assert_eq!(out.detail["asked"], 2);
        assert_eq!(out.detail["marked"], 1);
        assert_eq!(out.detail["unread"], 0);
        assert!(!out.note.contains("沒檢查"), "{}", out.note);
    }

    #[test]
    fn a_long_message_is_read_up_to_three_items() {
        let text = "字".repeat(PIECE_CHARS * 4 + 1);
        let parts = pieces(&text);
        assert_eq!(parts.len(), PIECES_PER_MESSAGE);
        assert!(parts.iter().all(|p| p.chars().count() == PIECE_CHARS));
        assert_eq!(pieces("短"), vec!["短".to_string()]);
    }
}
