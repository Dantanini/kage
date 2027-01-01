
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use anyhow::Context as _;

use crate::calendar::{event_line, Event, EventLink};
use crate::cron::{CronJob, Schedule};

/// A move must hold this long before it is acted on — editing on a phone is
/// checked once, not mid-edit (same rule as the calendar change check).
pub const SETTLE: chrono::Duration = chrono::Duration::minutes(5);
/// Undo records are kept this long.
pub const UNDO_KEEP: chrono::Duration = chrono::Duration::days(7);

/// One reminder tied to the event, as the model and the notices see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tied {
    /// Its `/joblist` number.
    pub id: u32,
    /// Its job name.
    pub name: String,
    /// When it fires.
    pub at: DateTime<Utc>,
    /// What it says or asks, in one line.
    pub text: String,
    /// 💬 plain text (true) or 🧠 a model turn.
    pub notify_only: bool,
}

/// A live one-off job with an id, as [`Tied`]; `None` for anything else.
pub fn tied_of(job: &CronJob) -> Option<Tied> {
    let Schedule::OnceAt(raw) = &job.schedule else { return None };
    let at = crate::cron::parse_once_at(raw).ok()?;
    Some(Tied {
        id: job.id?,
        name: job.name.clone(),
        at,
        text: crate::bot::joblist_view::job_title(job),
        notify_only: job.notify_only,
    })
}

fn when(t: DateTime<Utc>, tz: &FixedOffset) -> String {
    let l = t.with_timezone(tz);
    let wd = ["一", "二", "三", "四", "五", "六", "日"][chrono::Datelike::weekday(&l).num_days_from_monday() as usize];
    format!("{}（{wd}）{}", l.format("%m/%d"), l.format("%H:%M"))
}

fn glyph(t: &Tied) -> &'static str {
    if t.notify_only { "💬" } else { "🧠" }
}

/// What the model is asked. `calendar_block` is its view of the calendar, so
/// it can see what the new time collides with.
pub fn build_prompt(
    before: &EventLink,
    after: &Event,
    tied: &[Tied],
    calendar_block: &str,
    now_line: &str,
    tz: &FixedOffset,
) -> String {
    let mut s = format!(
        "{now_line}[行程連動檢查] 有一筆行程改了時間，下面是綁在它上面的提醒（都是為這筆行程做準備的）。\
         請逐則決定怎麼處理。{calendar_block}\n\
         行程：{}\n原本：{}\n現在：{}\n綁定的提醒：\n",
        after.summary,
        event_line(&before.as_event(), tz),
        event_line(after, tz)
    );
    for t in tied {
        s.push_str(&format!("#{} {} {}「{}」\n", t.id, glyph(t), when(t.at, tz), t.text));
    }
    s.push_str(
        "\n每則提醒回一行，格式只能是下面三種之一（時間是台北時間）：\n\
         #編號 KEEP\n#編號 MOVE YYYY-MM-DD HH:MM\n#編號 CANCEL\n\
         判斷原則：行程往後移，準備提醒通常跟著移同樣的時間差；往前移要確認提醒還來得及；\
         提醒跟這筆行程已經沒關係或沒意義了才 CANCEL。\n\
         如果這次改期會造成問題（準備來不及、撞到別的安排、需要通知誰），另外加一行「WARN: 一句話」，最多兩行；\
         沒有問題就不要寫 WARN。這些會貼在全家都看得到的 topic，不要寫只有 owner 能看的記憶內容。\
         不要寫其他內容，不要用任何 [KAGE_*] 標記。\n",
    );
    s
}

/// What to do with one tied reminder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Leave it.
    Keep,
    /// Fire it at this instant instead.
    Move(DateTime<Utc>),
    /// Stop it.
    Cancel,
}

/// Parse the model's reply: one action per known id (an id it skipped, or
/// answered unreadably, is kept — the safe default), plus its warnings.
pub fn parse_decisions(reply: &str, ids: &[u32], tz: &FixedOffset) -> (HashMap<u32, Action>, Vec<String>) {
    let mut out: HashMap<u32, Action> = ids.iter().map(|&i| (i, Action::Keep)).collect();
    let mut warns = Vec::new();
    for line in reply.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(w) = line.strip_prefix("WARN:").or_else(|| line.strip_prefix("WARN：")) {
            let w = w.trim();
            if !w.is_empty() && warns.len() < 2 {
                warns.push(w.to_string());
            }
            continue;
        }
        let Some(rest) = line.strip_prefix('#') else { continue };
        let mut parts = rest.split_whitespace();
        let Some(id) = parts.next().and_then(|n| n.parse::<u32>().ok()) else { continue };
        if !out.contains_key(&id) {
            continue;
        }
        let action = match parts.next().map(str::to_ascii_uppercase).as_deref() {
            Some("KEEP") => Action::Keep,
            Some("CANCEL") => Action::Cancel,
            Some("MOVE") => {
                let raw: Vec<&str> = parts.collect();
                let parsed = chrono::NaiveDateTime::parse_from_str(&raw.join(" "), "%Y-%m-%d %H:%M")
                    .ok()
                    .and_then(|n| tz.from_local_datetime(&n).single())
                    .map(|t| t.with_timezone(&Utc));
                match parsed {
                    Some(t) => Action::Move(t),
                    None => continue,
                }
            }
            _ => continue,
        };
        out.insert(id, action);
    }
    (out, warns)
}

/// What actually happened to one reminder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Left as it was.
    Kept,
    /// Moved.
    Moved {
        /// Old time.
        from: DateTime<Utc>,
        /// New time.
        to: DateTime<Utc>,
    },
    /// Cancelled (paused; ↩️ brings it back).
    Cancelled,
    /// Asked to move to a time already past or too close — kept instead.
    NotMoved {
        /// The time asked for.
        to: DateTime<Utc>,
    },
}

/// The notice after a move.
pub fn notice_moved(before: &EventLink, after: &Event, outcomes: &[(Tied, Outcome)], warns: &[String], tz: &FixedOffset) -> String {
    let mut s = format!(
        "📅 行程改了：{}\n原本 {} → 現在 {}\n綁在上面的提醒：\n",
        after.summary,
        event_line(&before.as_event(), tz),
        event_line(after, tz)
    );
    for (t, o) in outcomes {
        let line = match o {
            Outcome::Kept => format!("照舊（{}）", when(t.at, tz)),
            Outcome::Moved { from, to } => format!("{} → {}", when(*from, tz), when(*to, tz)),
            Outcome::Cancelled => format!("取消（原 {}）", when(t.at, tz)),
            Outcome::NotMoved { to } => format!("照舊（{}；建議改到的 {} 已經過了）", when(t.at, tz), when(*to, tz)),
        };
        s.push_str(&format!("- {}「{}」{line}\n", glyph(t), t.text));
    }
    for w in warns {
        s.push_str(&format!("⚠ {w}\n"));
    }
    s
}

/// The notice after a deletion.
pub fn notice_gone(before: &EventLink, tied: &[Tied], tz: &FixedOffset) -> String {
    let mut s = format!(
        "📅 行程刪除了：{}\n綁在上面的提醒都取消了：\n",
        event_line(&before.as_event(), tz)
    );
    for t in tied {
        s.push_str(&format!("- {}「{}」（原 {}）\n", glyph(t), t.text, when(t.at, tz)));
    }
    s
}

/// The notice when no model could be asked or it did not answer.
pub fn notice_unjudged(before: &EventLink, after: &Event, tied: &[Tied], why: &str, tz: &FixedOffset) -> String {
    let mut s = format!(
        "📅 行程改了：{}\n原本 {} → 現在 {}\n綁在上面的提醒都先照舊，沒能自動判斷（{why}），請看一下要不要改：\n",
        after.summary,
        event_line(&before.as_event(), tz),
        event_line(after, tz)
    );
    for t in tied {
        s.push_str(&format!("- #{} {}「{}」{}\n", t.id, glyph(t), t.text, when(t.at, tz)));
    }
    s
}

/// How to put one job back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Restore {
    /// Job name.
    pub name: String,
    /// Its schedule before.
    pub schedule: Schedule,
    /// Whether it was enabled before.
    pub enabled: bool,
}

/// One ↩️ button's worth of restores. The link itself is not restored: it
/// already points at the event as it is now, so an undo does not re-trigger.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoRecord {
    /// Button id.
    pub id: String,
    /// When made.
    pub created_at: DateTime<Utc>,
    /// What to put back.
    pub restores: Vec<Restore>,
    /// Already pressed.
    #[serde(default)]
    pub used: bool,
}

/// `<cron root>/link-undo.json`.
pub fn undo_path(cron_root: &Path) -> PathBuf {
    cron_root.join("link-undo.json")
}

/// Read the undo records, without changing anything. Only a missing file is
/// empty; bad or unreadable data is an error here. The write path
/// ([`load_for_update`]) decides what to do about a bad file.
pub fn load_undo(cron_root: &Path) -> anyhow::Result<Vec<UndoRecord>> {
    match std::fs::read_to_string(undo_path(cron_root)) {
        Ok(body) => serde_json::from_str(&body).context("invalid linked undo store"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).context("could not read linked undo store"),
    }
}

fn load_for_update(cron_root: &Path, now: DateTime<Utc>) -> anyhow::Result<Vec<UndoRecord>> {
    let path = undo_path(cron_root);
    let body = match std::fs::read(&path) {
        Ok(body) => body,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("could not read linked undo store"),
    };
    let parse_error = match serde_json::from_slice(&body) {
        Ok(list) => return Ok(list),
        Err(e) => e,
    };
    let stem = format!("link-undo.json.corrupt-{}", now.timestamp_millis());
    let aside = (0..)
        .map(|n| cron_root.join(if n == 0 { stem.clone() } else { format!("{stem}-{n}") }))
        .find(|p| !p.exists())
        .expect("an unused name");
    std::fs::rename(&path, &aside).context("could not move the bad linked undo store aside")?;
    tracing::warn!(
        target: "kage::cron::linked",
        kept = %aside.display(),
        "linked undo store was not valid JSON ({parse_error}); kept aside, starting empty"
    );
    Ok(Vec::new())
}

fn save_undo(cron_root: &Path, list: &[UndoRecord]) -> anyhow::Result<()> {
    let path = undo_path(cron_root);
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec_pretty(list)?;
    let mut file = std::fs::File::create(&tmp).context("could not create linked undo temporary file")?;
    file.write_all(&body)?;
    file.sync_all()?;
    std::fs::rename(&tmp, &path).context("could not replace linked undo store")?;
    #[cfg(unix)]
    std::fs::File::open(cron_root)?.sync_all()?;
    Ok(())
}

// One kage process owns the cron root. Serialize the entire read/modify/write
// transaction, including pushes outside CronStore's async lock. Never hold
// this lock across an await; readers see atomic file replacements.
static UNDO_IO: Mutex<()> = Mutex::new(());

fn fresh_undo_id(list: &[UndoRecord]) -> anyhow::Result<String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let random = SystemRandom::new();
    loop {
        let mut bytes = [0u8; 16];
        random.fill(&mut bytes).map_err(|_| anyhow::anyhow!("undo id entropy unavailable"))?;
        let id = format!("u1{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
        // Independent of now, event/job names and process lifetime. Also
        // reject a random collision with a persisted id (used ones included).
        if !list.iter().any(|r| r.id == id) {
            return Ok(id);
        }
    }
}

/// Keep `restores` behind a new, durably saved button id. Old timestamp ids
/// remain readable. Ambiguous old ids are retired before pruning, so removing
/// an expired twin cannot accidentally make a previously unsafe button valid.
pub fn push_undo(cron_root: &Path, restores: Vec<Restore>, now: DateTime<Utc>) -> anyhow::Result<String> {
    let _guard = UNDO_IO.lock().unwrap_or_else(|p| p.into_inner());
    let mut list = load_for_update(cron_root, now)?;
    let id = fresh_undo_id(&list)?;
    let mut counts = HashMap::new();
    for r in &list {
        *counts.entry(r.id.clone()).or_insert(0usize) += 1;
    }
    for r in &mut list {
        if counts[&r.id] > 1 {
            r.used = true;
        }
    }
    list.retain(|r| now - r.created_at < UNDO_KEEP);
    list.push(UndoRecord { id: id.clone(), created_at: now, restores, used: false });
    save_undo(cron_root, &list)?;
    Ok(id)
}

/// Claim exactly one record. Unknown, expired or used ids return `Ok(None)`.
/// Duplicates (even used/expired twins) and I/O errors fail closed; a bad file
/// is kept aside first (see [`load_for_update`]), so its ids are unknown. Persist the
/// claim before returning restores: replay after a restart cannot consume it
/// again. This is at-most-once, not a transaction with the job-file writes.
pub fn take_undo(cron_root: &Path, id: &str, now: DateTime<Utc>) -> anyhow::Result<Option<UndoRecord>> {
    let _guard = UNDO_IO.lock().unwrap_or_else(|p| p.into_inner());
    let mut list = load_for_update(cron_root, now)?;
    let mut matches = list.iter().enumerate().filter(|(_, r)| r.id == id);
    let Some((index, _)) = matches.next() else { return Ok(None) };
    anyhow::ensure!(matches.next().is_none(), "ambiguous linked undo id; refusing to restore any activity");
    let rec = &mut list[index];
    if rec.used || now - rec.created_at >= UNDO_KEEP {
        return Ok(None);
    }
    rec.used = true;
    let out = rec.clone();
    save_undo(cron_root, &list)?;
    Ok(Some(out))
}

/// The ↩️ button's data.
pub fn undo_data(id: &str) -> String {
    format!("lku:{id}")
}

/// Parse a ↩️ button's data.
pub fn undo_from_data(data: &str) -> Option<String> {
    if data.len() > 64 {
        return None;
    }
    data.strip_prefix("lku:")
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        .map(String::from)
}

/// Pure settle rule: the first sighting of `signature` for `key` starts the
/// clock, a different signature restarts it, and the same one is ready once
/// [`SETTLE`] has passed.
pub fn settle(seen: &mut HashMap<String, (DateTime<Utc>, String)>, key: &str, signature: &str, now: DateTime<Utc>) -> bool {
    match seen.get(key) {
        Some((since, sig)) if sig == signature => now - *since >= SETTLE,
        _ => {
            seen.insert(key.to_string(), (now, signature.to_string()));
            false
        }
    }
}

static SEEN: Mutex<Option<HashMap<String, (DateTime<Utc>, String)>>> = Mutex::new(None);

/// [`settle`] on the process-wide memory.
pub fn settled(key: &str, signature: &str, now: DateTime<Utc>) -> bool {
    let mut g = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    settle(g.get_or_insert_with(HashMap::new), key, signature, now)
}

/// Forget `key` (nothing changed, or it was handled).
pub fn forget(key: &str) {
    let mut g = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(m) = g.as_mut() {
        m.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tz() -> FixedOffset {
        crate::cron::taipei_offset()
    }
    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }
    fn link() -> EventLink {
        EventLink {
            calendar: "家族".into(),
            event_id: "g1".into(),
            start: "2026-12-16T15:00:00+08:00".into(),
            end: "2026-12-18T11:00:00+08:00".into(),
            all_day: false,
            summary: "住宿｜藍天會館".into(),
        }
    }
    fn moved() -> Event {
        let mut e = link().as_event();
        e.start = "2026-12-17T15:00:00+08:00".into();
        e.end = "2026-12-19T11:00:00+08:00".into();
        e
    }
    fn tied() -> Vec<Tied> {
        vec![
            Tied { id: 12, name: "a".into(), at: at("2026-12-14T01:00:00Z"), text: "會員優惠要先登錄".into(), notify_only: true },
            Tied { id: 13, name: "b".into(), at: at("2026-12-15T12:00:00Z"), text: "確認房型".into(), notify_only: false },
        ]
    }

    #[test]
    fn the_prompt_carries_both_times_every_reminder_and_the_contract() {
        let p = build_prompt(&link(), &moved(), &tied(), "\n[行事曆]\n", "【現在時間】x\n", &tz());
        assert!(p.starts_with("【現在時間】x"));
        assert!(p.contains("原本：12/16（三）15:00–12/18（五）11:00 住宿｜藍天會館"), "{p}");
        assert!(p.contains("現在：12/17（四）15:00–12/19（六）11:00 住宿｜藍天會館"), "{p}");
        assert!(p.contains("#12 💬 12/14（一）09:00「會員優惠要先登錄」"), "{p}");
        assert!(p.contains("#13 🧠 12/15（二）20:00「確認房型」"), "{p}");
        for needle in ["#編號 KEEP", "#編號 MOVE YYYY-MM-DD HH:MM", "#編號 CANCEL", "WARN: 一句話", "[行事曆]"] {
            assert!(p.contains(needle), "missing {needle}");
        }
    }

    #[test]
    fn decisions_parse_and_anything_unclear_is_kept() {
        let reply = "#12 MOVE 2026-12-15 09:00\n#13 cancel\n#99 CANCEL\n#12 MOVE 明天\nWARN: 優惠登錄要提早\nWARN：第二條\nWARN: 第三條不收\n隨便一句";
        let (d, warns) = parse_decisions(reply, &[12, 13, 14], &tz());
        assert_eq!(d[&12], Action::Move(at("2026-12-15T01:00:00Z")), "an unreadable later line does not undo a good one");
        assert_eq!(d[&13], Action::Cancel);
        assert_eq!(d[&14], Action::Keep, "not answered → kept");
        assert!(!d.contains_key(&99), "unknown ids are ignored");
        assert_eq!(warns, vec!["優惠登錄要提早".to_string(), "第二條".to_string()]);
    }

    #[test]
    fn notices_say_what_changed() {
        let t = tied();
        let outcomes = vec![
            (t[0].clone(), Outcome::Moved { from: t[0].at, to: at("2026-12-15T01:00:00Z") }),
            (t[1].clone(), Outcome::Cancelled),
        ];
        let n = notice_moved(&link(), &moved(), &outcomes, &["優惠登錄要提早".into()], &tz());
        assert!(n.starts_with("📅 行程改了：住宿｜藍天會館"), "{n}");
        assert!(n.contains("- 💬「會員優惠要先登錄」12/14（一）09:00 → 12/15（二）09:00"), "{n}");
        assert!(n.contains("- 🧠「確認房型」取消（原 12/15（二）20:00）"), "{n}");
        assert!(n.contains("⚠ 優惠登錄要提早"), "{n}");
        let g = notice_gone(&link(), &t, &tz());
        assert!(g.contains("行程刪除了") && g.contains("「會員優惠要先登錄」（原 12/14（一）09:00）"), "{g}");
        let u = notice_unjudged(&link(), &moved(), &t, "逾時", &tz());
        assert!(u.contains("沒能自動判斷（逾時）") && u.contains("#12"), "{u}");
    }

    #[test]
    fn regression_same_batch_buttons_target_their_own_activity() {
        let dir = tempfile::tempdir().unwrap();
        let now = at("2026-12-11T15:00:00Z");
        let a = push_undo(dir.path(), vec![restore("activity-a")], now).unwrap();
        let b = push_undo(dir.path(), vec![restore("activity-b")], now).unwrap();
        let callback = undo_from_data(&undo_data(&b)).unwrap();
        let got = take_undo(dir.path(), &callback, now).unwrap().unwrap();
        assert_eq!(got.restores[0].name, "activity-b", "B's button must never restore A");
        assert_ne!(a, b, "a batch shares now, not an undo identity");
        assert!(take_undo(dir.path(), &b, now).unwrap().is_none());
        assert_eq!(take_undo(dir.path(), &a, now).unwrap().unwrap().restores[0].name, "activity-a");
    }

    fn restore(name: &str) -> Restore {
        Restore { name: name.into(), schedule: Schedule::OnceAt("2026-12-14T09:00:00+08:00".into()), enabled: true }
    }

    fn legacy(id: &str, now: DateTime<Utc>, used: bool) -> UndoRecord {
        UndoRecord { id: id.into(), created_at: now, restores: vec![restore("legacy")], used }
    }

    #[test]
    fn regression_legacy_duplicates_fail_closed_even_with_used_or_expired_twins() {
        let dir = tempfile::tempdir().unwrap();
        let now = at("2026-12-11T15:00:00Z");
        let id = now.timestamp_millis().to_string();
        for (twin_time, twin_used) in [(now, false), (now, true), (now - UNDO_KEEP, false)] {
            save_undo(dir.path(), &[legacy(&id, now, false), legacy(&id, twin_time, twin_used)]).unwrap();
            let before = std::fs::read(undo_path(dir.path())).unwrap();
            for _ in 0..2 {
                assert!(take_undo(dir.path(), &id, now).is_err(), "no duplicate may be selected");
            }
            assert_eq!(std::fs::read(undo_path(dir.path())).unwrap(), before, "ambiguous reads never consume either entry");
        }
    }

    #[test]
    fn regression_pruning_cannot_make_an_ambiguous_legacy_button_valid() {
        let dir = tempfile::tempdir().unwrap();
        let now = at("2026-12-11T15:00:00Z");
        let id = now.timestamp_millis().to_string();
        save_undo(dir.path(), &[legacy(&id, now, false), legacy(&id, now - UNDO_KEEP, true)]).unwrap();
        let fresh = push_undo(dir.path(), vec![restore("new")], now).unwrap();
        assert_ne!(fresh, id);
        assert!(take_undo(dir.path(), &id, now).unwrap().is_none(), "pruning the twin must not revive this id");
        let list = load_undo(dir.path()).unwrap();
        assert_eq!(list.iter().filter(|r| r.id == id).count(), 1);
        assert!(list.iter().find(|r| r.id == id).unwrap().used);
    }

    #[test]
    fn regression_single_legacy_record_without_used_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let now = at("2026-12-11T15:00:00Z");
        let id = now.timestamp_millis().to_string();
        let mut record = serde_json::to_value(legacy(&id, now, false)).unwrap();
        record.as_object_mut().unwrap().remove("used");
        std::fs::write(undo_path(dir.path()), serde_json::to_vec(&vec![record]).unwrap()).unwrap();
        let fresh = push_undo(dir.path(), vec![], now).unwrap();
        assert_ne!(fresh, id);
        let got = take_undo(dir.path(), &undo_from_data(&undo_data(&id)).unwrap(), now).unwrap().unwrap();
        assert_eq!(got.restores[0].name, "legacy");
        assert!(got.restores[0].enabled);
        assert_eq!(serde_json::to_value(&got.restores[0].schedule).unwrap(), serde_json::to_value(restore("legacy").schedule).unwrap());
        assert!(take_undo(dir.path(), &id, now).unwrap().is_none());
    }

    #[test]
    fn regression_write_failure_does_not_issue_or_consume_an_undo() {
        let dir = tempfile::tempdir().unwrap();
        let now = at("2026-12-11T15:00:00Z");
        let id = push_undo(dir.path(), vec![restore("a")], now).unwrap();
        let tmp = undo_path(dir.path()).with_extension("json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        assert!(push_undo(dir.path(), vec![], now).is_err());
        assert!(take_undo(dir.path(), &id, now).is_err());
        let list = load_undo(dir.path()).unwrap();
        assert_eq!(list.len(), 1);
        assert!(!list[0].used);
        std::fs::remove_dir(tmp).unwrap();
        assert!(take_undo(dir.path(), &id, now).unwrap().is_some());
        assert!(take_undo(dir.path(), &id, now).unwrap().is_none());
    }

    /// Files in `dir` that a bad store was moved aside to.
    fn kept_aside(dir: &Path) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("link-undo.json.corrupt-"))
            .collect();
        out.sort();
        out
    }

    #[test]
    fn regression_corrupt_store_is_kept_aside_and_undo_starts_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let now = at("2026-12-11T15:00:00Z");
        std::fs::write(undo_path(dir.path()), "[broken").unwrap();
        let id = push_undo(dir.path(), vec![restore("after")], now).expect("a bad file does not block new buttons");
        let kept = kept_aside(dir.path());
        assert_eq!(kept.len(), 1, "the bad file is kept: {kept:?}");
        assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), "[broken", "kept as it was");
        assert_eq!(load_undo(dir.path()).unwrap().len(), 1, "the store starts over with only the new record");
        assert_eq!(take_undo(dir.path(), &id, now).unwrap().unwrap().restores[0].name, "after");
        // A second bad file later is kept too, not written over the first.
        std::fs::write(undo_path(dir.path()), "{also broken").unwrap();
        push_undo(dir.path(), vec![], now).unwrap();
        assert_eq!(kept_aside(dir.path()).len(), 2, "an earlier kept file is never replaced");
    }

    #[test]
    fn regression_a_press_on_a_corrupt_store_keeps_it_aside_too() {
        let dir = tempfile::tempdir().unwrap();
        let now = at("2026-12-11T15:00:00Z");
        std::fs::write(undo_path(dir.path()), [0xff, 0xfe, b'[']).unwrap(); // not even UTF-8
        assert!(take_undo(dir.path(), "123", now).unwrap().is_none(), "the record is unknown, not an error");
        assert!(!undo_path(dir.path()).exists(), "the bad file is not left in place");
        assert_eq!(std::fs::read(&kept_aside(dir.path())[0]).unwrap(), vec![0xff, 0xfe, b'[']);
    }

    #[test]
    fn regression_an_unreadable_store_still_fails_closed() {
        // Not "bad JSON" but "cannot read": nothing is moved and nothing issued.
        let dir = tempfile::tempdir().unwrap();
        let now = at("2026-12-11T15:00:00Z");
        std::fs::create_dir(undo_path(dir.path())).unwrap();
        assert!(push_undo(dir.path(), vec![], now).is_err());
        assert!(take_undo(dir.path(), "123", now).is_err());
        assert!(undo_path(dir.path()).is_dir(), "left where it was");
        assert!(kept_aside(dir.path()).is_empty());
    }

    #[test]
    fn regression_parallel_pushes_and_clicks_are_serialized() {
        let dir = tempfile::tempdir().unwrap();
        let now = at("2026-12-11T15:00:00Z");
        let barrier = std::sync::Barrier::new(16);
        let ids = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16).map(|i| {
                let root = dir.path();
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    push_undo(root, vec![restore(&format!("activity-{i}"))], now).unwrap()
                })
            }).collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
        });
        assert_eq!(ids.iter().collect::<std::collections::HashSet<_>>().len(), 16);
        assert_eq!(load_undo(dir.path()).unwrap().len(), 16, "no lost writes");
        let successes = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16).map(|_| {
                let root = dir.path();
                let barrier = &barrier;
                let id = &ids[0];
                scope.spawn(move || {
                    barrier.wait();
                    take_undo(root, id, now).unwrap().is_some() as usize
                })
            }).collect();
            handles.into_iter().map(|h| h.join().unwrap()).sum::<usize>()
        });
        assert_eq!(successes, 1, "only one concurrent click can consume the record");
        assert_eq!(load_undo(dir.path()).unwrap().iter().filter(|r| r.used).count(), 1);
    }

    #[test]
    fn regression_callbacks_fit_telegrams_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let now = at("2026-12-11T15:00:00Z");
        let id = push_undo(dir.path(), vec![restore(&"活動🗓️".repeat(1000))], now).unwrap();
        let data = undo_data(&id);
        assert_eq!(data.len(), 38, "lku: + u1 + 128 random bits in hex");
        assert!(data.is_ascii());
        assert_eq!(undo_from_data(&data), Some(id));
        let boundary = format!("lku:{}", "a".repeat(60));
        assert_eq!(boundary.len(), 64);
        assert!(undo_from_data(&boundary).is_some());
        for bad in [format!("{boundary}a"), "lku:".into(), "other:123".into(), format!("lku:{}", "日".repeat(21)), "lku:a:b".into()] {
            assert!(undo_from_data(&bad).is_none(), "invalid callback: {bad}");
        }
    }

    #[test]
    fn undo_records_are_used_once_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let now = at("2026-12-11T15:00:00Z");
        let r = Restore { name: "a".into(), schedule: Schedule::OnceAt("2026-12-14T09:00:00+08:00".into()), enabled: true };
        let id = push_undo(dir.path(), vec![r], now).unwrap();
        assert_eq!(undo_from_data(&undo_data(&id)), Some(id.clone()));
        assert!(undo_data(&id).len() < 64);
        let got = take_undo(dir.path(), &id, now).unwrap().expect("first press");
        assert_eq!(got.restores[0].name, "a");
        assert!(take_undo(dir.path(), &id, now).unwrap().is_none(), "a second press does nothing");
        let old = push_undo(dir.path(), vec![], now).unwrap();
        assert!(take_undo(dir.path(), &old, now + UNDO_KEEP).unwrap().is_none(), "expired at exactly seven days");
    }

    #[test]
    fn a_move_is_acted_on_once_it_holds_still() {
        let mut seen = HashMap::new();
        let t0 = at("2026-12-11T15:00:00Z");
        assert!(!settle(&mut seen, "g1", "A", t0), "first sighting starts the clock");
        assert!(!settle(&mut seen, "g1", "A", t0 + chrono::Duration::minutes(4)));
        assert!(!settle(&mut seen, "g1", "B", t0 + chrono::Duration::minutes(6)), "edited again → restart");
        assert!(settle(&mut seen, "g1", "B", t0 + chrono::Duration::minutes(11)));
    }

    #[test]
    fn only_live_one_offs_with_an_id_can_be_tied() {
        let mut j = CronJob {
            id: Some(42),
            name: "self-旅遊-1026-0900".into(),
            schedule: Schedule::DailyAt("09:00".into()),
            agent: "旅遊".into(),
            prompt: String::new(),
            notify_only: false,
            message: None,
            weekdays: vec![],
            enabled: true,
            created_by: None,
            description: None,
            dispatcher: None,
            model: None,
            effort: None,
            tier: None,
            limit_minutes: None,
            render_model: None,
            maintenance: None,
            pipeline: None,
            worklist: None,
            fired_at: None,
            render_html: false,
            linked: None,
            ack: None,
            picks: Vec::new(),
            requested_by: None,
            wait: Vec::new(),
        };
        j.schedule = Schedule::OnceAt("2026-12-14T09:00:00+08:00".into());
        j.notify_only = true;
        j.message = Some("會員優惠要先登錄".into());
        j.created_by = Some(crate::cron::SELF_SCHEDULE_AUTHOR.into());
        let t = tied_of(&j).expect("a one-off with an id");
        assert_eq!((t.id, t.at, t.text.as_str()), (j.id.unwrap(), at("2026-12-14T01:00:00Z"), "會員優惠要先登錄"));
        j.schedule = Schedule::DailyAt("09:00".into());
        assert!(tied_of(&j).is_none(), "recurring jobs are not tied");
    }

    /// Production code only, comment lines dropped.
    fn prod(src: &str) -> String {
        src[..src.find("\n#[cfg(test)]").unwrap_or(src.len())]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn body(src: &str, sig: &str) -> String {
        let f = &src[src.find(sig).unwrap_or_else(|| panic!("{sig} missing"))..];
        f[..f[1..].find("\n    }\n").map(|i| i + 1).unwrap_or(f.len())].to_string()
    }

    #[test]
    fn tied_reminders_are_wired_end_to_end() {
        let reply = prod(include_str!("../bot/agent_reply.rs"));
        assert!(
            reply.contains(&format!("self_schedule::{}(scheduled, crate::calendar::link_for_code)", "resolve_links")),
            "for=#code resolved for every path"
        );
        let store = prod(include_str!("mod.rs"));
        assert!(store.contains(&format!("linked: req.{}.clone()", "linked")), "the booking keeps the link");
        let sched = prod(include_str!("scheduler.rs"));
        let gone = body(&sched, "async fn linked_event_gone(");
        assert!(gone.contains("j.enabled = false;") && gone.contains("j.linked = None;"), "deleted → paused, untied");
        assert!(gone.contains(&format!("linked::{}(&root, restores, now)", "push_undo")), "undo kept");
        let moved = body(&sched, "async fn linked_event_moved(");
        let ask = moved.find(".dispatch_ephemeral(agent").expect("a model is asked");
        let parse = moved.find(&format!("linked::{}(text, &ids, &tz)", "parse_decisions")).expect("its reply parsed");
        let apply = moved.find(".modify_job(&t.name").expect("then applied");
        assert!(ask < parse && parse < apply);
        assert!(moved.contains("j.linked = link_now;"), "links follow the event, so nothing re-triggers");
        assert!(moved.contains(&format!("linked::{}(", "notice_unjudged")), "no answer → nothing moved, a person asked");
        let pass = body(&sched, "pub async fn reconcile_linked(");
        assert!(pass.contains(&format!("linked::{}(&link.event_id, &signature, now)", "settled")), "only once it holds still");
        let notice = body(&sched, "async fn post_linked_notice(");
        assert!(notice.contains(&format!("linked::{}(&id)", "undo_data")), "the ↩️ button");
        let needle = format!("linked::{}(data)", "undo_from_data");
        assert!(prod(include_str!("../bot/teloxide_runner.rs")).contains(&needle), "↩️ routed");
        let raw = include_str!("../bot/teloxide_runner.rs");
        let raw = &raw[..raw.find("\n#[cfg(test)]").unwrap_or(raw.len())];
        let wall = raw.find("// Owner-only gate for the admin callbacks below").expect("the owner wall");
        assert!(raw.find(&needle).unwrap() > wall, "↩️ is owner-gated like every job button");
    }
}
