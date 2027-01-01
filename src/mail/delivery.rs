
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveTime, Utc};
use serde::{Deserialize, Serialize};

use super::pick::Depth;
use super::seen::Seen;
use super::{Digest, MailItem};
use crate::calendar::{AddRequest, Event};

/// Environment override for the time the slots are counted from, `HH:MM` Taipei.
pub const DIGEST_AT_ENV: &str = "KAGE_GMAIL_DIGEST_AT";
/// Hours between two reads. Divides the day, so the slots fall on the same
/// clock times every day.
pub const SLOT_HOURS: i64 = 4;
/// From this hour (Taipei) a message makes no sound…
pub const QUIET_FROM_HOUR: u32 = 23;
/// …until this hour.
pub const QUIET_UNTIL_HOUR: u32 = 7;
/// Most calendar proposals per digest — the same cap as one agent reply.
pub const MAX_IDEAS: usize = crate::calendar::MAX_ADDS_PER_REPLY;
/// Longest proposal title, in characters.
pub const TITLE_CHARS: usize = 40;
/// No record → look back this far.
const FIRST_WINDOW_HOURS: i64 = 24;
/// Down for days → still only this far back, not a flood.
const MAX_WINDOW_HOURS: i64 = 48;
/// Longest error text quoted to the owner.
const ERROR_CHARS: usize = 200;

/// What happened last, kept in `<data_dir>/mail/digest-last.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Last attempt (good or failed) — at most one per slot.
    #[serde(default)]
    pub attempted: Option<DateTime<Utc>>,
    /// End of the last window actually read — where the next one starts.
    #[serde(default)]
    pub covered: Option<DateTime<Utc>>,
    /// When he was last told that mail could not be read — set only once the
    /// notice really went out ([`failure_told`]), cleared by a good read.
    #[serde(default)]
    pub failure_told: Option<DateTime<Utc>>,
    /// The last full read that succeeded ([`depth`]).
    #[serde(default)]
    pub full: Option<DateTime<Utc>>,
    /// Promotions have been judged up to here — where the next full read's
    /// promotions start ([`promotions_from`]). Moves with [`Record::full`],
    /// except after a full read that was not judged: then it stays at the
    /// start of that read's promotions, which are still to be judged.
    #[serde(default)]
    pub promotions: Option<DateTime<Utc>>,
}

/// What to do with one read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Not granted: do nothing, record nothing.
    Off,
    /// Read fine, nothing worth a message.
    Quiet,
    /// Message the owner; then propose `ideas`.
    Send {
        /// The digest. The 「按 ✅」 line is added by the sender with
        /// [`compose`] once the ideas are registered and it knows how many
        /// became proposals — a date already on the calendar is refused there.
        text: String,
        /// All-day proposals posted under it.
        ideas: Vec<AddRequest>,
        picked: Vec<super::pick::PickedRecord>,
    },
    /// Tell the owner why mail could not be read.
    Failed(String),
    /// Mail could not be read again, and he was already told today: say
    /// nothing more until tomorrow or the next good read.
    StillFailing,
}

/// The time the slots are counted from. Anything that is not a valid `HH:MM`
/// keeps 07:30, so a typo delays nothing.
pub fn digest_at(env: Option<&str>) -> NaiveTime {
    env.and_then(|s| NaiveTime::parse_from_str(s.trim(), "%H:%M").ok())
        .unwrap_or_else(|| NaiveTime::from_hms_opt(7, 30, 0).expect("07:30 is a time"))
}

/// Where the [`Record`] lives.
pub fn record_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mail").join("digest-last.json")
}

/// Missing or unreadable → empty (the worst case is one extra digest).
pub fn read_record(path: &Path) -> Record {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Written through a temp file and a rename, so a crash leaves the old one.
pub fn write_record(path: &Path, r: &Record) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string(r).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

/// When the day of reads `now` falls in began: the latest `at` (Taipei)
/// that is not after `now`. Before `at`, that is yesterday's.
pub fn day_start(now: DateTime<Utc>, at: NaiveTime, tz: &FixedOffset) -> DateTime<Utc> {
    let local = now.with_timezone(tz).naive_local();
    let mut anchor = local.date().and_time(at);
    if local < anchor {
        anchor -= Duration::days(1);
    }
    now - (local - anchor)
}

/// When the slot `now` falls in began: the latest `at + k × SLOT_HOURS`
/// (Taipei) that is not after `now`.
pub fn slot_start(now: DateTime<Utc>, at: NaiveTime, tz: &FixedOffset) -> DateTime<Utc> {
    let into_day = now - day_start(now, at, tz);
    let slots = into_day.num_hours() / SLOT_HOURS;
    now - (into_day - Duration::hours(slots * SLOT_HOURS))
}

/// How much the read at `now` judges: full when no full read has succeeded
/// since [`day_start`], light otherwise. So the first read at or after `at`
/// is the full one; if it was missed or failed, the next read is; and the
/// reads before `at` (03:30) belong to the day before. A record from the
/// future (the clock ran backwards) counts for nothing.
pub fn depth(now: DateTime<Utc>, r: &Record, at: NaiveTime, tz: &FixedOffset) -> Depth {
    match r.full {
        Some(f) if f >= day_start(now, at, tz) && f <= now => Depth::Light,
        _ => Depth::Full,
    }
}

/// Where a read's promotions start. A full read goes back to where
/// promotions were last judged ([`Record::promotions`]) — the reads since
/// then left theirs for it — but never more than [`MAX_WINDOW_HOURS`]; a
/// light read, or a full one with nothing held back, starts at `since` like
/// the rest of its mail.
pub fn promotions_from(depth: Depth, now: DateTime<Utc>, r: &Record, since: DateTime<Utc>) -> DateTime<Utc> {
    match (depth, r.promotions) {
        (Depth::Full, Some(p)) if p < since => p.max(now - Duration::hours(MAX_WINDOW_HOURS)),
        _ => since,
    }
}

/// Not yet tried in the slot `now` falls in — so at most one read per slot,
/// and a slot missed while kage was down is read once when it comes back.
pub fn due(now: DateTime<Utc>, r: &Record, at: NaiveTime, tz: &FixedOffset) -> bool {
    match r.attempted {
        Some(a) => a < slot_start(now, at, tz),
        None => true,
    }
}

/// Night (Taipei [`QUIET_FROM_HOUR`] to [`QUIET_UNTIL_HOUR`]): whatever is
/// sent now is delivered without a sound.
pub fn silent(now: DateTime<Utc>, tz: &FixedOffset) -> bool {
    use chrono::Timelike;
    let hour = now.with_timezone(tz).hour();
    hour >= QUIET_FROM_HOUR || hour < QUIET_UNTIL_HOUR
}

/// He was already told today (Taipei) that mail could not be read, and no
/// good read has come since.
fn already_told_today(now: DateTime<Utc>, r: &Record, tz: &FixedOffset) -> bool {
    r.failure_told.is_some_and(|t| t.with_timezone(tz).date_naive() == now.with_timezone(tz).date_naive())
}

/// `r`, noting that the failure notice went out at `now`. The sender calls
/// this only after the notice was really sent: one that did not reach him
/// leaves the record as it was, so the next slot's failure is told again.
pub fn failure_told(r: Record, now: DateTime<Utc>) -> Record {
    Record { failure_told: Some(now), ..r }
}

/// From the end of the last good read, but never more than two days back;
/// no record (or a clock that ran backwards) → the last day.
pub fn window_start(now: DateTime<Utc>, r: &Record) -> DateTime<Utc> {
    match r.covered {
        Some(c) if c < now => c.max(now - Duration::hours(MAX_WINDOW_HOURS)),
        _ => now - Duration::hours(FIRST_WINDOW_HOURS),
    }
}

pub(crate) fn trim_title(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() <= TITLE_CHARS {
        return s.to_string();
    }
    let mut t: String = s.chars().take(TITLE_CHARS - 1).collect();
    t.push('…');
    t
}

/// All-day proposals for [`Digest::dated`] — the days the pick model named:
/// today or later, one per (mail, date), nearest first, at most
/// [`MAX_IDEAS`]. Titled with the subject; the family member edits it in
/// Google if they want more.
pub fn calendar_ideas(items: &[MailItem], d: &Digest, today: NaiveDate) -> Vec<AddRequest> {
    let mut seen: Vec<(String, NaiveDate)> = Vec::new();
    for (id, date) in &d.dated {
        if *date >= today && !seen.iter().any(|(i, x)| i == id && x == date) {
            seen.push((id.clone(), *date));
        }
    }
    seen.sort_by_key(|(_, date)| *date);
    seen.into_iter()
        .filter_map(|(id, date)| {
            let m = items.iter().find(|m| m.id == id)?;
            let subject = if m.subject.trim().is_empty() { "（信件）" } else { m.subject.as_str() };
            Some(AddRequest {
                cal: None,
                event: Event {
                    start: date.format("%Y-%m-%d").to_string(),
                    end: (date + Duration::days(1)).format("%Y-%m-%d").to_string(),
                    all_day: true,
                    summary: trim_title(subject),
                    location: None,
                    day_off: false,
                    id: None,
                    creator: None,
                },
            })
        })
        .take(MAX_IDEAS)
        .collect()
}

/// The message itself: the digest, plus one line when proposals follow.
pub fn compose(digest: &str, proposed: usize) -> String {
    if proposed == 0 {
        return digest.to_string();
    }
    format!("{digest}\n\n下面 {proposed} 則是信裡之後要處理的日期，要加日曆就按 ✅（不按就不會加）")
}

/// Why mail could not be read, and the usual fix.
pub fn failure_text(err: &str) -> String {
    let mut e: String = err.chars().take(ERROR_CHARS).collect();
    if err.chars().count() > ERROR_CHARS {
        e.push('…');
    }
    format!(
        "⚠ 今天沒讀到信箱：{e}\n最近改過 Google 密碼或撤銷過授權的話，要重跑一次 scripts/gmail_auth.py。"
    )
}

/// Note added when the model pick failed and the keyword digest went out.
pub fn fallback_note(why: &str) -> String {
    let mut w: String = why.chars().take(ERROR_CHARS).collect();
    if why.chars().count() > ERROR_CHARS {
        w.push('…');
    }
    format!("\n\n（今天模型挑信沒成功：{w}；這份是關鍵字版）")
}

/// The pick prompt for a good read, `None` when there is nothing for the
/// model to judge (not granted, failed read, or nothing left after the fixed
/// rules) — then no model turn is spent.
pub fn pick_prompt(
    fetched: &Result<Option<Vec<MailItem>>, String>,
    now: DateTime<Utc>,
    seen: &Seen,
    tz: &FixedOffset,
    depth: Depth,
) -> Option<String> {
    let Ok(Some(items)) = fetched else { return None };
    let today = now.with_timezone(tz).date_naive();
    let (cands, _) = super::pick::prefilter(items, seen, today, depth);
    if cands.is_empty() {
        return None;
    }
    Some(super::pick::build_prompt(&cands, tz, today, depth))
}

/// Records for the keyword digest (the fallback): every listed mail, with its
/// kind as the reason and the kind's fixed step as the action.
fn keyword_records(items: &[MailItem], seen: &Seen, today: NaiveDate) -> Vec<super::pick::PickedRecord> {
    items
        .iter()
        .filter_map(|m| super::classify(m).map(|c| (c, m)))
        .filter(|(c, m)| !super::seen::is_routine(m, *c, seen, today))
        .map(|(c, m)| super::pick::PickedRecord {
            from: m.from.clone(),
            subject: m.subject.clone(),
            reason: c.label().to_string(),
            action: c.action().to_string(),
            source: "keywords".into(),
            due: None,
            id: m.id.clone(),
        })
        .collect()
}

pub fn plan(
    fetched: Result<Option<Vec<MailItem>>, String>,
    now: DateTime<Utc>,
    r: &Record,
    seen: &Seen,
    tz: &FixedOffset,
    depth: Depth,
    pick: Option<Result<String, String>>,
) -> (Plan, Option<Record>, Option<Seen>) {
    match fetched {
        Ok(None) => (Plan::Off, None, None),
        Err(e) => {
            let tried =
                Some(Record { attempted: Some(now), covered: r.covered, failure_told: r.failure_told, ..r.clone() });
            if already_told_today(now, r, tz) {
                (Plan::StillFailing, tried, None)
            } else {
                (Plan::Failed(failure_text(&e)), tried, None)
            }
        }
        Ok(Some(items)) => {
            let today = now.with_timezone(tz).date_naive();
            let (cands, routine) = super::pick::prefilter(&items, seen, today, depth);
            let parsed = pick.map(|p| p.and_then(|t| super::pick::parse_picks(&t, cands.len(), today)));
            let judged = !matches!(parsed, Some(Err(_)));
            let (full, promotions) = match depth {
                Depth::Full if judged => (Some(now), Some(now)),
                Depth::Full => (r.full, Some(promotions_from(depth, now, r, window_start(now, r)))),
                Depth::Light => (r.full, r.promotions),
            };
            let read = Record { attempted: Some(now), covered: Some(now), failure_told: None, full, promotions };
            let (digest, shown, picked) = match parsed {
                Some(Ok(picks)) => super::digest_from_picks(&cands, &picks, &routine, today, seen),
                Some(Err(why)) => {
                    let (d, shown) = super::digest_and_shown(&items, today, seen);
                    let d = d.map(|mut d| {
                        d.text.push_str(&fallback_note(&why));
                        d
                    });
                    (d, shown, keyword_records(&items, seen, today))
                }
                None => {
                    let (d, shown) = super::digest_and_shown(&items, today, seen);
                    (d, shown, keyword_records(&items, seen, today))
                }
            };
            let mut next = seen.clone();
            for id in &shown {
                next.mark(id, today);
            }
            next.prune(today);
            let plan = match digest {
                None => Plan::Quiet,
                Some(d) => {
                    let ideas = calendar_ideas(&items, &d, today);
                    Plan::Send { text: d.text, ideas, picked }
                }
            };
            (plan, Some(read), Some(next))
        }
    }
}

pub async fn pick_and_plan<A, AF, S, SF>(
    fetched: Result<Option<Vec<MailItem>>, String>,
    now: DateTime<Utc>,
    r: &Record,
    seen: &Seen,
    tz: &FixedOffset,
    depth: Depth,
    ask: A,
    search: S,
) -> (Plan, Option<Record>, Option<Seen>)
where
    A: Fn(String) -> AF,
    AF: std::future::Future<Output = Result<String, String>>,
    S: Fn(String, usize) -> SF,
    SF: std::future::Future<Output = Result<Option<Vec<MailItem>>, String>>,
{
    let fresh_from = window_start(now, r).timestamp_millis();
    let (judging, held): (Vec<String>, usize) = match &fetched {
        Ok(Some(items)) => (
            items.iter().map(|m| m.id.clone()).collect(),
            items.iter().filter(|m| m.received_ms < fresh_from).count(),
        ),
        _ => (Vec::new(), 0),
    };
    let search = |q: String| {
        let found = search(q, held);
        let judging = &judging;
        async move { found.await.map(|hits| hits.map(|h| h.into_iter().filter(|m| !judging.contains(&m.id)).collect())) }
    };
    let pick = match (pick_prompt(&fetched, now, seen, tz, depth), depth) {
        (Some(prompt), Depth::Full) => Some(super::pick::ask_with_lookups(prompt, ask, search, tz).await),
        (Some(prompt), Depth::Light) => Some(ask(prompt).await),
        (None, _) => None,
    };
    if let Some(Err(e)) = &pick {
        tracing::warn!(target: "kage::mail", "mail pick turn failed, falling back to keywords: {e}");
    }
    plan(fetched, now, r, seen, tz, depth, pick)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn tz() -> FixedOffset {
        FixedOffset::east_opt(8 * 3600).unwrap()
    }
    /// Taipei wall clock → UTC.
    fn at(y: i32, m: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        tz().with_ymd_and_hms(y, m, d, h, mi, 0).unwrap().with_timezone(&Utc)
    }
    fn seven_thirty() -> NaiveTime {
        NaiveTime::from_hms_opt(7, 30, 0).unwrap()
    }
    fn mail(id: &str, subject: &str, snippet: &str) -> MailItem {
        MailItem {
            id: id.into(),
            from: "通知 <noreply@example.com>".into(),
            subject: subject.into(),
            snippet: snippet.into(),
            received_ms: 1,
            labels: vec!["INBOX".into()],
        }
    }

    #[test]
    fn digest_time_defaults_and_overrides() {
        assert_eq!(digest_at(None), seven_thirty());
        assert_eq!(digest_at(Some("06:45")), NaiveTime::from_hms_opt(6, 45, 0).unwrap());
        // Garbage keeps the default rather than silently never running.
        assert_eq!(digest_at(Some("早上")), seven_thirty());
        assert_eq!(digest_at(Some("25:00")), seven_thirty());
    }

    #[test]
    fn a_slot_begins_every_four_hours_from_the_digest_time() {
        let t = seven_thirty();
        for (h, mi, sh, smi) in [(7, 30, 7, 30), (11, 29, 7, 30), (11, 30, 11, 30), (15, 31, 15, 30), (19, 30, 19, 30), (23, 45, 23, 30)] {
            assert_eq!(slot_start(at(2026, 10, 25, h, mi), t, &tz()), at(2026, 10, 25, sh, smi), "{h:02}:{mi:02}");
        }
        // Before the day's first slot: still in last night's.
        assert_eq!(slot_start(at(2026, 10, 25, 0, 10), t, &tz()), at(2026, 10, 24, 23, 30));
        assert_eq!(slot_start(at(2026, 10, 25, 3, 29), t, &tz()), at(2026, 10, 24, 23, 30));
        assert_eq!(slot_start(at(2026, 10, 25, 3, 30), t, &tz()), at(2026, 10, 25, 3, 30));
        assert_eq!(slot_start(at(2026, 10, 25, 7, 29), t, &tz()), at(2026, 10, 25, 3, 30));
        // Another digest time moves every slot with it.
        let six = NaiveTime::from_hms_opt(6, 0, 0).unwrap();
        assert_eq!(slot_start(at(2026, 10, 25, 9, 59), six, &tz()), at(2026, 10, 25, 6, 0));
        assert_eq!(slot_start(at(2026, 10, 25, 5, 0), six, &tz()), at(2026, 10, 25, 2, 0));
        // Seconds into a slot do not move its start.
        let late = at(2026, 10, 25, 11, 30) + Duration::seconds(59);
        assert_eq!(slot_start(late, t, &tz()), at(2026, 10, 25, 11, 30));
    }

    #[test]
    fn due_once_in_every_slot() {
        let t = seven_thirty();
        // Never run: due whenever kage first looks.
        assert!(due(at(2026, 10, 25, 7, 29), &Record::default(), t, &tz()));
        assert!(due(at(2026, 10, 25, 7, 30), &Record::default(), t, &tz()));
        // Read at 07:31 → not again in that slot, however often the loop wakes…
        let ran = Record { attempted: Some(at(2026, 10, 25, 7, 31)), covered: None, failure_told: None, full: None, promotions: None };
        assert!(!due(at(2026, 10, 25, 7, 36), &ran, t, &tz()));
        assert!(!due(at(2026, 10, 25, 11, 29), &ran, t, &tz()));
        // …and again in each slot after it.
        assert!(due(at(2026, 10, 25, 11, 30), &ran, t, &tz()));
        assert!(due(at(2026, 10, 25, 23, 59), &ran, t, &tz()));
        // Six reads in a day, not seven: each slot once.
        let mut r = Record::default();
        let mut reads = 0;
        let mut now = at(2026, 10, 25, 7, 30);
        while now < at(2026, 10, 26, 7, 30) {
            if due(now, &r, t, &tz()) {
                reads += 1;
                r.attempted = Some(now);
            }
            now += Duration::minutes(5);
        }
        assert_eq!(reads, 6);
        // The night slots are read too (Taipei time, not UTC).
        let evening = Record { attempted: Some(at(2026, 10, 25, 19, 31)), covered: None, failure_told: None, full: None, promotions: None };
        assert!(due(at(2026, 10, 25, 23, 30), &evening, t, &tz()));
        let night = Record { attempted: Some(at(2026, 10, 25, 23, 31)), covered: None, failure_told: None, full: None, promotions: None };
        assert!(!due(at(2026, 10, 26, 1, 0), &night, t, &tz()));
        assert!(due(at(2026, 10, 26, 3, 30), &night, t, &tz()));
        // kage was down over several slots → one read when it comes back.
        let yesterday = Record { attempted: Some(at(2026, 10, 24, 7, 30)), covered: None, failure_told: None, full: None, promotions: None };
        assert!(due(at(2026, 10, 25, 12, 0), &yesterday, t, &tz()));
        let back = Record { attempted: Some(at(2026, 10, 25, 12, 0)), covered: None, failure_told: None, full: None, promotions: None };
        assert!(!due(at(2026, 10, 25, 12, 5), &back, t, &tz()));
        assert!(due(at(2026, 10, 25, 15, 30), &back, t, &tz()));
    }

    #[test]
    fn the_night_is_silent_and_the_day_is_not() {
        for (h, mi, quiet) in [(23, 0, true), (23, 30, true), (0, 0, true), (3, 30, true), (6, 59, true), (7, 0, false), (7, 30, false), (11, 30, false), (19, 30, false), (22, 59, false)] {
            assert_eq!(silent(at(2026, 10, 25, h, mi), &tz()), quiet, "{h:02}:{mi:02} Taipei");
        }
    }

    /// A broken grant fails every slot; he hears about it once a day.
    #[test]
    fn a_failure_that_repeats_is_told_once_a_day() {
        let good = at(2026, 10, 24, 19, 30);
        let mut r = Record { attempted: Some(good), covered: Some(good), failure_told: None, full: None, promotions: None };
        let mut told = Vec::new();
        for (d, h) in [(24, 23), (25, 3), (25, 7), (25, 11), (25, 15), (25, 19), (25, 23), (26, 3)] {
            let now = at(2026, 10, d, h, 30);
            let (p, rec, seen) = plan(Err("invalid_grant".into()), now, &r, &Seen::default(), &tz(), Depth::Full, None);
            assert_eq!(seen, None);
            let rec = rec.expect("every failed attempt is recorded, so the slot is not retried");
            assert_eq!((rec.attempted, rec.covered), (Some(now), Some(good)), "the window is kept");
            assert_eq!(rec.failure_told, r.failure_told, "planning alone never claims he was told");
            r = match p {
                Plan::Failed(text) => {
                    assert!(text.contains("invalid_grant"), "{text}");
                    told.push((d, h));
                    // The notice went out.
                    failure_told(rec, now)
                }
                Plan::StillFailing => rec,
                other => panic!("unexpected {other:?}"),
            };
        }
        assert_eq!(told, vec![(24, 23), (25, 3), (26, 3)], "the first failure of each Taipei day");
        // A good read in between starts over: the next failure is news again.
        let ok = at(2026, 10, 26, 7, 30);
        let (_, rec, _) = plan(Ok(Some(Vec::new())), ok, &r, &Seen::default(), &tz(), Depth::Full, None);
        let rec = rec.unwrap();
        assert_eq!(rec.failure_told, None, "a good read clears it");
        let (p, _, _) = plan(Err("invalid_grant".into()), at(2026, 10, 26, 11, 30), &rec, &Seen::default(), &tz(), Depth::Full, None);
        assert!(matches!(p, Plan::Failed(_)), "{p:?}");
    }

    /// Review of the four-hour PR, round 1: a notice Telegram refused was
    /// never read by him, so the next slot's failure must still be told.
    #[test]
    fn a_failure_notice_that_did_not_go_out_is_told_again_next_slot() {
        let good = at(2026, 10, 24, 23, 30);
        let r = Record { attempted: Some(good), covered: Some(good), failure_told: None, full: None, promotions: None };
        let first = at(2026, 10, 25, 3, 30);
        let (p, rec, _) = plan(Err("invalid_grant".into()), first, &r, &Seen::default(), &tz(), Depth::Full, None);
        assert!(matches!(p, Plan::Failed(_)), "{p:?}");
        // The send failed, so the record is written as planned — not marked.
        let unsent = rec.unwrap();
        assert_eq!(unsent.failure_told, None);
        assert!(!due(at(2026, 10, 25, 3, 35), &unsent, seven_thirty(), &tz()), "the slot itself is not retried");
        let next = at(2026, 10, 25, 7, 30);
        let (p, rec, _) = plan(Err("invalid_grant".into()), next, &unsent, &Seen::default(), &tz(), Depth::Full, None);
        assert!(matches!(p, Plan::Failed(_)), "same day, but he has not been told yet: {p:?}");
        // This one went out → the rest of the day is quiet.
        let sent = failure_told(rec.unwrap(), next);
        assert_eq!(sent, Record { attempted: Some(next), covered: Some(good), failure_told: Some(next), full: None, promotions: None });
        let (p, _, _) = plan(Err("invalid_grant".into()), at(2026, 10, 25, 11, 30), &sent, &Seen::default(), &tz(), Depth::Full, None);
        assert_eq!(p, Plan::StillFailing);
    }

    /// A record written before `failure_told` existed still reads.
    #[test]
    fn an_older_record_reads_without_the_new_field() {
        let r: Record = serde_json::from_str(r#"{"attempted":"2026-10-25T00:00:00Z","covered":null}"#).unwrap();
        assert_eq!(r.failure_told, None);
        assert!(r.attempted.is_some());
    }

    #[test]
    fn window_starts_where_the_last_one_ended() {
        let now = at(2026, 10, 25, 7, 30);
        assert_eq!(window_start(now, &Record::default()), now - Duration::hours(24));
        let r = Record { attempted: None, covered: Some(at(2026, 10, 24, 7, 30)), failure_told: None, full: None, promotions: None };
        assert_eq!(window_start(now, &r), at(2026, 10, 24, 7, 30));
        // Down for a week → only the last 48 hours, not a flood.
        let old = Record { attempted: None, covered: Some(at(2026, 10, 18, 7, 30)), failure_told: None, full: None, promotions: None };
        assert_eq!(window_start(now, &old), now - Duration::hours(48));
        // A clock that ran backwards does not make an empty window.
        let future = Record { attempted: None, covered: Some(at(2026, 10, 26, 7, 30)), failure_told: None, full: None, promotions: None };
        assert_eq!(window_start(now, &future), now - Duration::hours(24));
    }

    #[test]
    fn record_round_trips_and_missing_or_garbled_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let p = record_path(dir.path());
        assert_eq!(p, dir.path().join("mail").join("digest-last.json"));
        assert_eq!(read_record(&p), Record::default());
        let r = Record { attempted: Some(at(2026, 10, 25, 7, 30)), covered: Some(at(2026, 10, 25, 7, 30)), failure_told: None, full: None, promotions: None };
        write_record(&p, &r).unwrap();
        assert_eq!(read_record(&p), r);
        assert!(!p.with_extension("json.tmp").exists());
        std::fs::write(&p, "{not json").unwrap();
        assert_eq!(read_record(&p), Record::default());
    }

    #[test]
    fn ungranted_is_off_and_leaves_no_trace() {
        let now = at(2026, 10, 25, 7, 30);
        let (plan, rec, seen) = plan(Ok(None), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, None);
        assert_eq!(plan, Plan::Off);
        // Nothing recorded, so granting at 09:00 still gets today's digest.
        assert_eq!(rec, None);
        assert_eq!(seen, None, "and no seen record either");
    }

    #[test]
    fn nothing_worth_saying_is_quiet_but_counts_as_covered() {
        let now = at(2026, 10, 25, 7, 30);
        let items = vec![mail("1", "週末特賣", "全館八折")];
        let (p, rec, _) = plan(Ok(Some(items)), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, None);
        assert_eq!(p, Plan::Quiet);
        assert_eq!(rec, Some(Record { attempted: Some(now), covered: Some(now), failure_told: None, full: Some(now), promotions: Some(now) }));
    }

    #[test]
    fn the_keyword_digest_shows_dates_but_proposes_none() {
        let now = at(2026, 10, 25, 7, 30);
        let items = vec![
            mail("1", "門診預約提醒", "您預約 11月5日 上午門診"),
            mail("2", "帳單已出", "繳費期限 2026/10/20"), // already past
        ];
        let (p, rec, _) = plan(Ok(Some(items)), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, None);
        let Plan::Send { text, ideas, .. } = p else { panic!("expected a digest, got {p:?}") };
        assert!(text.contains("門診預約提醒") && text.contains("（提到 11/05）"), "{text}");
        assert!(!text.contains("按 ✅"), "{text}");
        assert!(ideas.is_empty(), "no model judged these dates: {ideas:?}");
        assert_eq!(rec, Some(Record { attempted: Some(now), covered: Some(now), failure_told: None, full: Some(now), promotions: Some(now) }));
    }

    /// The proposal itself: an all-day event on the day the model named,
    /// titled with the subject.
    #[test]
    fn a_day_the_model_named_becomes_an_all_day_proposal() {
        let now = at(2026, 10, 25, 7, 30);
        let items = vec![mail("1", "門診預約提醒", "您預約 11月5日 上午門診")];
        let answer = "1｜門診預約｜準時到｜2026-11-05".to_string();
        let (p, _, _) = plan(Ok(Some(items)), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, Some(Ok(answer)));
        let Plan::Send { text, ideas, picked } = p else { panic!("expected a digest, got {p:?}") };
        assert!(text.contains("（11/05 要處理）"), "{text}");
        assert_eq!(ideas.len(), 1, "{ideas:?}");
        assert_eq!(ideas[0].event.start, "2026-11-05");
        assert_eq!(ideas[0].event.end, "2026-11-06", "all-day end is exclusive");
        assert!(ideas[0].event.all_day);
        assert_eq!(ideas[0].event.summary, "門診預約提醒");
        assert_eq!(ideas[0].cal, None);
        assert_eq!(picked[0].due, NaiveDate::from_ymd_opt(2026, 11, 5), "the day is kept on record");
    }

    #[test]
    fn a_sign_in_notice_carrying_todays_date_is_listed_but_not_proposed() {
        let now = at(2030, 1, 2, 10, 30);
        let items = vec![
            mail("1", "範例服務甲登入通知", "範例登入事件 2030/01/02 09:00"),
            mail("2", "範例服務乙登入通知", "登入事件 01/02 09:01"),
        ];
        let answer = "1｜範例甲登入｜確認是不是本人｜無\n2｜範例乙登入｜確認是不是本人｜無".to_string();
        let (p, _, _) = plan(Ok(Some(items)), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, Some(Ok(answer)));
        let Plan::Send { text, ideas, picked } = p else { panic!("expected a digest, got {p:?}") };
        assert!(text.starts_with("📬 信箱：2 封值得看"), "{text}");
        assert!(text.contains("範例服務甲登入通知") && text.contains("範例服務乙登入通知"), "{text}");
        assert!(!text.contains("提到") && !text.contains("要處理"), "no date is shown as something to do: {text}");
        assert!(ideas.is_empty(), "what already happened is not proposed: {ideas:?}");
        assert!(picked.iter().all(|r| r.due.is_none()), "{picked:?}");
    }

    /// A day the model names that is already gone is not proposed either,
    /// and a three-column answer (no date column) proposes nothing.
    #[test]
    fn a_past_day_or_a_missing_date_column_proposes_nothing() {
        let now = at(2026, 11, 11, 7, 30);
        for answer in ["1｜帳單｜繳費｜2026-11-10", "1｜帳單，期限 11/20｜11/20 前繳費"] {
            let items = vec![mail("1", "電子帳單", "繳費期限 11月20日")];
            let (p, _, _) =
                plan(Ok(Some(items)), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, Some(Ok(answer.to_string())));
            let Plan::Send { text, ideas, .. } = p else { panic!("expected a digest, got {p:?}") };
            assert!(text.contains("電子帳單"), "{text}");
            assert!(!text.contains("要處理"), "{answer}: no day is shown as still ahead: {text}");
            assert!(ideas.is_empty(), "{answer}: {ideas:?}");
        }
    }

    #[test]
    fn ideas_are_deduplicated_capped_and_titles_trimmed() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 25).unwrap();
        let long = "訂房確認".to_string() + &"很長".repeat(50);
        let items = vec![
            mail("1", "門診預約提醒", "11月5日 門診，11月5日 請準時"),
            mail("2", &long, "入住 11月6日"),
            mail("3", "學校通知", "11月7日 親師座談、11月8日 運動會"),
        ];
        let on = |id: &str, day: u32| (id.to_string(), NaiveDate::from_ymd_opt(2026, 11, day).unwrap());
        let d = Digest {
            text: String::new(),
            picked: 3,
            dated: vec![on("3", 8), on("1", 5), on("1", 5), on("2", 6), on("3", 7), on("1", 4)],
        };
        let ideas = calendar_ideas(&items, &d, today);
        assert_eq!(ideas.len(), MAX_IDEAS, "{ideas:?}");
        assert_eq!(ideas[0].event.start, "2026-11-04", "nearest first: {ideas:?}");
        assert_eq!(ideas.iter().filter(|i| i.event.start == "2026-11-05").count(), 1, "same mail, same date once");
        let booked = ideas.iter().find(|i| i.event.start == "2026-11-06").expect("booking idea");
        assert!(booked.event.summary.chars().count() <= TITLE_CHARS, "{}", booked.event.summary);
        assert!(text_without_ideas_is_unchanged(&items, today));
    }

    fn text_without_ideas_is_unchanged(items: &[MailItem], today: NaiveDate) -> bool {
        let d = crate::mail::digest(items, today, &Seen::default()).unwrap();
        compose(&d.text, 0) == d.text
    }

    #[test]
    fn the_calendar_line_counts_what_was_proposed() {
        assert_eq!(compose("摘要", 0), "摘要", "no proposals, no line");
        let t = compose("摘要", 2);
        assert!(t.starts_with("摘要\n\n"), "{t}");
        assert!(t.contains("下面 2 則") && t.contains("之後要處理的日期") && t.contains("按 ✅"), "{t}");
    }

    #[test]
    fn a_failure_says_why_once_and_keeps_the_window() {
        let now = at(2026, 10, 25, 7, 30);
        let before = Record { attempted: Some(at(2026, 10, 24, 7, 30)), covered: Some(at(2026, 10, 24, 7, 30)), failure_told: None, full: None, promotions: None };
        let mut kept = Seen::default();
        kept.mark("abc", NaiveDate::from_ymd_opt(2026, 10, 24).unwrap());
        let (p, rec, seen) = plan(Err("gmail token 400 Bad Request: invalid_grant".into()), now, &before, &kept, &tz(), Depth::Full, None);
        assert_eq!(seen, None, "a failed read leaves the seen record alone");
        let Plan::Failed(text) = p else { panic!("expected a failure notice, got {p:?}") };
        assert!(text.contains("invalid_grant"), "{text}");
        assert!(text.contains("gmail_auth.py"), "tells him how to fix it: {text}");
        // This slot is done (no retry every five minutes), but the next
        // window still starts where the last good read ended.
        assert_eq!(rec, Some(Record { attempted: Some(now), covered: before.covered, failure_told: None, full: None, promotions: None }));
    }

    #[test]
    fn a_daily_mail_is_listed_twice_then_goes_quiet() {
        let payment = |id: &str, d: u32| MailItem {
            id: id.into(),
            from: "examplepay <service@examplepay.invalid>".into(),
            subject: format!("【examplepay】定期定額 11/{d:02} 扣款通知"),
            snippet: format!("您於 2026/11/{d:02} 扣款 NT$1,000 成功"),
            received_ms: 1,
            labels: vec!["INBOX".into()],
        };
        let mut seen = Seen::default();
        let mut sent = Vec::new();
        for (i, d) in [1u32, 2, 3, 4].into_iter().enumerate() {
            let now = at(2026, 11, d, 7, 30);
            let (p, _, next) = plan(Ok(Some(vec![payment(&i.to_string(), d)])), now, &Record::default(), &seen, &tz(), Depth::Full, None);
            seen = next.expect("a good read updates the seen record");
            sent.push(p);
        }
        assert!(matches!(&sent[0], Plan::Send { text, .. } if text.contains("定期定額")), "{:?}", sent[0]);
        assert!(matches!(&sent[1], Plan::Send { text, .. } if text.contains("定期定額")), "{:?}", sent[1]);
        assert_eq!(sent[2], Plan::Quiet, "third day: only routine → nothing sent");
        assert_eq!(sent[3], Plan::Quiet);
        // Routine mail proposes no calendar dates even when it mentions one:
        // it never reaches the model, so the only candidate is the 門診 mail.
        let answer = "1｜門診預約｜準時到｜2026-11-20".to_string();
        let (p, _, _) = plan(
            Ok(Some(vec![payment("5", 5), mail("6", "門診預約提醒", "11月20日 門診")])),
            at(2026, 11, 5, 7, 30),
            &Record::default(),
            &seen,
            &tz(),
            Depth::Full,
            Some(Ok(answer)),
        );
        let Plan::Send { text, ideas, .. } = p else { panic!("expected a digest, got {p:?}") };
        assert_eq!(ideas.len(), 1, "{ideas:?}");
        assert_eq!(ideas[0].event.start, "2026-11-20");
        assert!(text.lines().last().unwrap().starts_with("🔁 例行信 1 封沒列：examplepay"), "{text}");
    }

    #[test]
    fn a_good_read_marks_every_pick_and_prunes_old_dates() {
        let now = at(2026, 11, 20, 7, 30);
        let mut old = Seen::default();
        old.mark("stale", NaiveDate::from_ymd_opt(2026, 11, 1).unwrap());
        let items = vec![
            mail("1", "電子帳單", ""),
            MailItem { from: "Google <g@g>".into(), ..mail("2", "安全性快訊", "新裝置登入") },
            mail("3", "週末特賣", "全館八折"),
        ];
        let ids: Vec<String> = items.iter().map(crate::mail::seen::kind_id).collect();
        let (_, _, next) = plan(Ok(Some(items)), now, &Record::default(), &old, &tz(), Depth::Full, None);
        let next = next.unwrap();
        assert_eq!(next.0.get(&ids[0]), Some(&vec!["2026-11-20".to_string()]));
        assert_eq!(next.0.get(&ids[1]), Some(&vec!["2026-11-20".to_string()]), "security is counted too");
        assert!(!next.0.contains_key(&ids[2]), "unpicked mail is not remembered");
        assert!(!next.0.contains_key("stale"), "older than two weeks is pruned");
    }

    /// Review of #353: a kind only counted as 「另 N 封」 (past the
    /// per-category cap) was never shown, so it must not start a streak.
    #[test]
    fn mail_past_the_per_category_cap_is_not_marked() {
        let now = at(2026, 11, 3, 7, 30);
        let words = ["甲", "乙", "丙", "丁", "戊", "己", "庚", "辛", "壬"];
        let items: Vec<MailItem> = words
            .iter()
            .enumerate()
            .map(|(i, w)| MailItem { received_ms: 100 + i as i64, ..mail(&i.to_string(), &format!("{w}帳單"), "") })
            .collect();
        assert!(items.len() > crate::mail::MAX_PER_CATEGORY);
        let oldest = crate::mail::seen::kind_id(&items[0]);
        let newest = crate::mail::seen::kind_id(&items[8]);
        let (p, _, next) = plan(Ok(Some(items)), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, None);
        let Plan::Send { text, .. } = p else { panic!("expected a digest, got {p:?}") };
        assert!(text.contains("另 1 封") && !text.contains("甲帳單"), "{text}");
        let next = next.unwrap();
        assert!(!next.0.contains_key(&oldest), "never shown → not counted");
        assert!(next.0.contains_key(&newest), "shown → counted");
    }

    #[test]
    fn failure_text_is_bounded() {
        let t = failure_text(&"x".repeat(5000));
        assert!(t.chars().count() < 400, "{}", t.chars().count());
    }


    fn gmail(id: &str, from: &str, subject: &str, snippet: &str) -> MailItem {
        MailItem {
            id: id.into(),
            from: from.into(),
            subject: subject.into(),
            snippet: snippet.into(),
            received_ms: 1_793_600_000_000 + id.len() as i64,
            labels: vec!["INBOX".into()],
        }
    }

    fn three() -> Vec<MailItem> {
        vec![
            gmail("a", "自來水公司 <notice@water.invalid>", "繳費通知", "請於 11月13日 前辦理"),
            gmail("bb", "電子報 <news@x.invalid>", "本週精選", "11月20日 活動"),
            gmail("ccc", "Google 日曆 <calendar-notification@google.com>", "通知：門診", "11月6日 門診"),
        ]
    }

    #[test]
    fn the_model_picks_the_list_and_only_picked_mail_gives_dates() {
        let now = at(2026, 11, 2, 7, 30);
        let items = three();
        let prompt = pick_prompt(&Ok(Some(items.clone())), now, &Seen::default(), &tz(), Depth::Full).expect("a prompt");
        assert!(prompt.contains("繳費通知") && prompt.contains("本週精選"));
        assert!(!prompt.contains("通知：門診"), "calendar notices never reach the model");
        // Candidates are newest first: bb (2), a (1).
        let answer = "2｜水費繳費通知，期限 11/13｜線上繳清｜2026-11-13".to_string();
        let (p, _, next) = plan(Ok(Some(items)), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, Some(Ok(answer)));
        let Plan::Send { text, ideas, picked } = p else { panic!("expected a digest, got {p:?}") };
        assert!(text.starts_with("📬 信箱：1 封值得看"), "{text}");
        assert!(text.contains("・自來水公司｜繳費通知 → 水費繳費通知，期限 11/13／線上繳清（11/13 要處理）"), "{text}");
        assert!(text.contains("其餘 1 封沒列"), "{text}");
        assert!(!text.contains("本週精選") && !text.contains("門診"), "{text}");
        assert_eq!(ideas.len(), 1, "dates only from the picked mail: {ideas:?}");
        assert_eq!(ideas[0].event.start, "2026-11-13");
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].due, NaiveDate::from_ymd_opt(2026, 11, 13));
        assert_eq!((picked[0].reason.as_str(), picked[0].source.as_str()), ("水費繳費通知，期限 11/13", "model"));
        // Only the picked kind counts as shown.
        let next = next.unwrap();
        assert!(next.days_before(&crate::mail::seen::kind_id(&three()[0]), NaiveDate::from_ymd_opt(2026, 11, 3).unwrap()) == 1);
        assert_eq!(next.0.len(), 1, "unpicked mail is not marked as shown");
    }

    #[test]
    fn nothing_picked_is_quiet() {
        let now = at(2026, 11, 2, 7, 30);
        let (p, rec, _) = plan(Ok(Some(three())), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, Some(Ok("無".into())));
        assert_eq!(p, Plan::Quiet);
        assert!(rec.is_some(), "the read still counts");
    }

    #[test]
    fn a_failed_or_unreadable_pick_falls_back_to_keywords_and_says_so() {
        let now = at(2026, 11, 2, 7, 30);
        for answer in [Err("agent 總管 timed out".to_string()), Ok("我覺得都不重要吧".to_string())] {
            let failed = answer.is_err();
            let (p, _, _) = plan(Ok(Some(three())), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, Some(answer));
            let Plan::Send { text, picked, ideas } = p else { panic!("expected the keyword digest, got {p:?}") };
            assert!(ideas.is_empty(), "the fallback cannot judge a date, so it proposes none: {ideas:?}");
            assert!(text.contains("（提到 11/13）"), "the date is still shown: {text}");
            assert!(text.starts_with("📬 信箱：挑出 1 封要處理的"), "{text}");
            assert!(text.contains("繳費通知"), "keyword digest (繳費 → 帳單): {text}");
            assert!(text.contains("這份是關鍵字版"), "{text}");
            if failed {
                assert!(text.contains("timed out"), "{text}");
            }
            assert!(!text.contains("通知：門診"), "calendar notices stay out of the fallback too: {text}");
            assert_eq!(picked.iter().map(|r| r.source.as_str()).collect::<Vec<_>>(), vec!["keywords"]);
        }
    }

    #[test]
    fn no_prompt_without_a_good_read_or_candidates() {
        let now = at(2026, 11, 2, 7, 30);
        assert!(pick_prompt(&Ok(None), now, &Seen::default(), &tz(), Depth::Full).is_none());
        assert!(pick_prompt(&Err("x".into()), now, &Seen::default(), &tz(), Depth::Full).is_none());
        let only_cal = vec![three().remove(2)];
        assert!(pick_prompt(&Ok(Some(only_cal)), now, &Seen::default(), &tz(), Depth::Full).is_none());
    }

    /// Review of the pick PR, round 1: the model picking everything must not
    /// build a message Telegram refuses.
    #[test]
    fn a_pick_of_everything_stays_under_telegrams_limit() {
        let now = at(2026, 11, 2, 7, 30);
        let long = "長".repeat(80);
        let items: Vec<MailItem> = (0..40)
            .map(|i| gmail(&"x".repeat(i + 1), &format!("寄件者{i} <s{i}@x.invalid>"), &format!("{long}{i}"), "11月20日"))
            .collect();
        let answer: String =
            (1..=40).map(|k| format!("{k}｜{}｜{}\n", "理".repeat(40), "做".repeat(40))).collect();
        let (p, _, next) = plan(Ok(Some(items)), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, Some(Ok(answer)));
        let Plan::Send { text, picked, ideas } = p else { panic!("expected a digest, got {p:?}") };
        assert!(text.chars().count() < 4000, "{} chars", text.chars().count());
        assert!(text.starts_with("📬 信箱：40 封值得看"), "{text}");
        assert!(text.contains(&format!("另 {} 封挑中沒列", 40 - crate::mail::MAX_PICKS_LISTED)), "{text}");
        assert_eq!(picked.len(), crate::mail::MAX_PICKS_LISTED, "only listed picks are recorded");
        assert_eq!(next.unwrap().0.len(), crate::mail::MAX_PICKS_LISTED, "only listed picks count as shown");
        assert!(ideas.len() <= MAX_IDEAS);
    }


    type Answer = std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>;
    type Found = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<Vec<MailItem>>, String>> + Send>>;
    type Log = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    fn model(answers: Vec<Result<String, String>>) -> (impl Fn(String) -> Answer, Log) {
        let log: Log = Default::default();
        let asked = log.clone();
        let answers = std::sync::Mutex::new(answers.into_iter());
        let f = move |p: String| -> Answer {
            asked.lock().unwrap().push(p);
            let next = answers.lock().unwrap().next().unwrap_or_else(|| Err("asked too often".into()));
            Box::pin(async move { next })
        };
        (f, log)
    }

    fn mailbox() -> (impl Fn(String, usize) -> Found, Log) {
        let log: Log = Default::default();
        let searched = log.clone();
        let f = move |q: String, _more: usize| -> Found {
            searched.lock().unwrap().push(q);
            Box::pin(async { Ok(Some(vec![gmail("old", "Shop <a@shop.example>", "訂單確認", "商品 已出貨")])) })
        };
        (f, log)
    }

    #[tokio::test]
    async fn what_the_model_found_in_old_mail_reaches_the_message() {
        let now = at(2026, 11, 2, 7, 30);
        let (ask, asked) = model(vec![Ok("查｜商品 收據".into()), Ok("2｜之前已經買過同一件｜不用再買｜無".into())]);
        let (search, searched) = mailbox();
        let (p, record, next) =
            pick_and_plan(Ok(Some(three())), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, ask, search).await;
        let Plan::Send { text, picked, .. } = p else { panic!("expected a digest, got {p:?}") };
        assert!(text.contains("之前已經買過同一件／不用再買"), "the second answer is what he reads: {text}");
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].source, "model", "not the keyword fallback");
        assert_eq!(*searched.lock().unwrap(), vec!["商品 收據".to_string()]);
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 2);
        assert!(asked[1].contains("搜尋「商品 收據」") && asked[1].contains("訂單確認"), "the old mail was shown");
        assert!(record.is_some() && next.is_some(), "a good read is recorded");
    }

    #[tokio::test]
    async fn without_a_search_one_turn_decides() {
        let now = at(2026, 11, 2, 7, 30);
        let (ask, asked) = model(vec![Ok("2｜水費繳費通知｜線上繳清｜無".into())]);
        let (search, searched) = mailbox();
        let (p, _, _) = pick_and_plan(Ok(Some(three())), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, ask, search).await;
        let Plan::Send { text, .. } = p else { panic!("expected a digest, got {p:?}") };
        assert!(text.contains("水費繳費通知／線上繳清"), "{text}");
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert!(searched.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_model_turn_falls_back_to_the_keywords() {
        let now = at(2026, 11, 2, 7, 30);
        let (ask, _) = model(vec![Err("quota".into())]);
        let (search, _) = mailbox();
        let (p, _, _) = pick_and_plan(Ok(Some(three())), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, ask, search).await;
        let Plan::Send { text, picked, .. } = p else { panic!("expected the keyword digest, got {p:?}") };
        assert!(text.contains("quota"), "the fallback says why: {text}");
        assert!(picked.iter().all(|r| r.source == "keywords"), "{picked:?}");
    }

    /// A good read with nothing left after the fixed rules: no model turn
    /// is spent and nothing is searched, and the read still counts.
    #[tokio::test]
    async fn a_read_with_nothing_left_to_judge_asks_nothing() {
        let now = at(2026, 11, 2, 7, 30);
        let (ask, asked) = model(vec![]);
        let (search, searched) = mailbox();
        let only_a_calendar_notice = vec![three().remove(2)];
        let (p, rec, _) =
            pick_and_plan(Ok(Some(only_a_calendar_notice)), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, ask, search).await;
        assert_eq!(p, Plan::Quiet);
        assert!(rec.is_some(), "the read still counts");
        assert!(asked.lock().unwrap().is_empty(), "nothing to judge, no turn");
        assert!(searched.lock().unwrap().is_empty(), "and nothing looked up");
    }

    #[tokio::test]
    async fn nothing_read_asks_nothing() {
        let now = at(2026, 11, 2, 7, 30);
        let (ask, asked) = model(vec![]);
        let (search, _) = mailbox();
        let (p, _, _) = pick_and_plan(Ok(None), now, &Record::default(), &Seen::default(), &tz(), Depth::Full, ask, search).await;
        assert!(matches!(p, Plan::Off), "{p:?}");
        assert!(asked.lock().unwrap().is_empty(), "no prompt, no turn");
    }

    // ── full and light reads ──

    fn full_at(t: DateTime<Utc>) -> Record {
        Record { attempted: Some(t), covered: Some(t), failure_told: None, full: Some(t), promotions: Some(t) }
    }

    fn promo(id: &str, subject: &str) -> MailItem {
        MailItem { labels: vec!["CATEGORY_PROMOTIONS".into()], ..gmail(id, "Shop <a@shop.example>", subject, "全館 8 折") }
    }

    /// One full read a day: the first at or after the digest time. The
    /// reads after it are light — the 03:30 one included, which belongs to
    /// the day before — and a day whose 07:30 read never happened gets its
    /// full read from whichever read comes next.
    #[test]
    fn the_first_read_at_or_after_the_digest_time_is_the_full_one() {
        let d = |r: &Record, now| depth(now, r, seven_thirty(), &tz());
        assert_eq!(d(&Record::default(), at(2026, 10, 25, 11, 30)), Depth::Full, "never read in full");
        let morning = full_at(at(2026, 10, 25, 7, 31));
        assert_eq!(d(&morning, at(2026, 10, 25, 11, 30)), Depth::Light);
        assert_eq!(d(&morning, at(2026, 10, 25, 23, 30)), Depth::Light);
        assert_eq!(d(&morning, at(2026, 10, 26, 3, 30)), Depth::Light, "03:30 is still the day before");
        assert_eq!(d(&morning, at(2026, 10, 26, 7, 29)), Depth::Light);
        assert_eq!(d(&morning, at(2026, 10, 26, 7, 30)), Depth::Full, "the new day's first read");
        // kage was down at 07:30: the read at noon is the day's full one.
        let yesterday = full_at(at(2026, 10, 24, 7, 31));
        assert_eq!(d(&yesterday, at(2026, 10, 25, 12, 0)), Depth::Full);
        // Exactly at the digest time counts for that day.
        assert_eq!(d(&full_at(at(2026, 10, 25, 7, 30)), at(2026, 10, 25, 11, 30)), Depth::Light);
        // A full read done in the small hours was the day before's.
        assert_eq!(d(&full_at(at(2026, 10, 25, 3, 31)), at(2026, 10, 25, 7, 30)), Depth::Full);
        // A record from the future is not believed.
        assert_eq!(d(&full_at(at(2026, 10, 27, 7, 31)), at(2026, 10, 25, 11, 30)), Depth::Full);
        // Another digest time moves the day with it.
        let nine = NaiveTime::from_hms_opt(9, 0, 0).unwrap();
        assert_eq!(depth(at(2026, 10, 26, 8, 0), &morning, nine, &tz()), Depth::Full, "07:31 was before yesterday's 09:00");
        assert_eq!(day_start(at(2026, 10, 26, 8, 0), nine, &tz()), at(2026, 10, 25, 9, 0));
        assert_eq!(day_start(at(2026, 10, 26, 9, 0), nine, &tz()), at(2026, 10, 26, 9, 0));
    }

    /// A full read's promotions go back to the last full read, so what the
    /// light reads left is all there — never more than two days of it.
    #[test]
    fn a_full_read_takes_promotions_from_the_last_full_read() {
        let now = at(2026, 10, 26, 7, 30);
        let since = at(2026, 10, 26, 3, 30);
        let last_full = at(2026, 10, 25, 7, 31);
        let r = Record { covered: Some(since), ..full_at(last_full) };
        assert_eq!(promotions_from(Depth::Full, now, &r, since), last_full);
        assert_eq!(promotions_from(Depth::Light, now, &r, since), since, "a light read takes none");
        assert_eq!(promotions_from(Depth::Full, now, &Record::default(), since), since, "no full read before");
        let long_ago = Record { covered: Some(since), ..full_at(at(2026, 10, 20, 7, 31)) };
        assert_eq!(promotions_from(Depth::Full, now, &long_ago, since), now - Duration::hours(48));
        // The last full read was also the last read: nothing was held back.
        assert_eq!(promotions_from(Depth::Full, now, &full_at(since), since), since);
    }

    /// Only a full read that was read and judged moves the mark: a light
    /// read leaves it, and so does a full one whose pick failed or could not
    /// be read — the next read is then full again.
    #[test]
    fn only_a_full_read_that_was_judged_counts_as_the_days_full_read() {
        let before = at(2026, 11, 1, 7, 31);
        let now = at(2026, 11, 2, 7, 30);
        let r = full_at(before);
        let rec = |depth, pick| plan(Ok(Some(three())), now, &r, &Seen::default(), &tz(), depth, pick).1.unwrap();
        let good = || Some(Ok("2｜水費繳費通知｜線上繳清｜無".to_string()));
        assert_eq!(rec(Depth::Full, good()).full, Some(now));
        assert_eq!(rec(Depth::Full, good()).promotions, Some(now), "and promotions are judged up to it");
        assert_eq!(rec(Depth::Light, good()).promotions, Some(before), "a light read judged none");
        assert_eq!(rec(Depth::Full, Some(Ok("無".into()))).full, Some(now), "「無」 is an answer");
        assert_eq!(rec(Depth::Full, None).full, Some(now), "nothing to judge is still a full read");
        assert_eq!(rec(Depth::Light, good()).full, Some(before), "a light read is not the full one");
        assert_eq!(rec(Depth::Light, None).full, Some(before));
        for failed in [Err("quota".to_string()), Ok("我看不懂".to_string())] {
            let after = rec(Depth::Full, Some(failed));
            assert_eq!(after.full, Some(before), "not judged → the next read is full again");
            assert_eq!(after.covered, Some(now), "the keyword digest still covered the window");
            assert_eq!(after.promotions, Some(before), "its promotions are still to be judged");
            assert_eq!(depth(now + Duration::hours(4), &after, seven_thirty(), &tz()), Depth::Full);
        }
        let (_, tried, _) = plan(Err("invalid_grant".into()), now, &r, &Seen::default(), &tz(), Depth::Full, None);
        let tried = tried.unwrap();
        assert_eq!((tried.full, tried.promotions), (Some(before), Some(before)), "a failed read is no full read");
        assert_eq!(depth(now + Duration::hours(4), &rec(Depth::Full, good()), seven_thirty(), &tz()), Depth::Light);
    }

    /// A light read shows the model no promotion and counts its numbers
    /// without them; the full read of the same mail shows it.
    #[test]
    fn a_light_read_keeps_promotions_from_the_model() {
        let now = at(2026, 11, 2, 11, 30);
        let items = vec![promo("p", "週末特價"), gmail("g", "GitHub <noreply@github.com>", "Your plan is changing", "下個月起")];
        let prompt = |depth| pick_prompt(&Ok(Some(items.clone())), now, &Seen::default(), &tz(), depth).expect("a prompt");
        assert!(prompt(Depth::Full).contains("週末特價"));
        let light = prompt(Depth::Light);
        assert!(!light.contains("週末特價") && light.contains("Your plan is changing"), "{light}");
        // 「1」 is the only candidate the light prompt listed.
        let answer = Some(Ok("1｜方案要變｜看新價格｜無".to_string()));
        let (p, _, _) = plan(Ok(Some(items.clone())), now, &Record::default(), &Seen::default(), &tz(), Depth::Light, answer);
        let Plan::Send { text, picked, .. } = p else { panic!("expected a digest, got {p:?}") };
        assert!(text.contains("方案要變／看新價格") && !text.contains("週末特價"), "{text}");
        assert_eq!(picked.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["g"]);
        // Only promotions → a light read has nothing to ask about.
        let only = vec![promo("p", "週末特價")];
        assert!(pick_prompt(&Ok(Some(only.clone())), now, &Seen::default(), &tz(), Depth::Light).is_none());
        assert!(pick_prompt(&Ok(Some(only)), now, &Seen::default(), &tz(), Depth::Full).is_some());
    }

    /// A light read asks the model once and never searches old mail — not
    /// even when the answer asks for a search, which is then just an answer
    /// that cannot be read.
    #[tokio::test]
    async fn a_light_read_asks_once_and_looks_up_nothing() {
        let now = at(2026, 11, 2, 11, 30);
        let (ask, asked) = model(vec![Ok("查｜商品 收據".into()), Ok("2｜不該問到第二次｜x｜無".into())]);
        let (search, searched) = mailbox();
        let (p, _, _) =
            pick_and_plan(Ok(Some(three())), now, &Record::default(), &Seen::default(), &tz(), Depth::Light, ask, search).await;
        assert_eq!(asked.lock().unwrap().len(), 1, "one turn");
        assert!(!asked.lock().unwrap()[0].contains("查｜"), "and its prompt offered no lookup");
        assert!(searched.lock().unwrap().is_empty(), "no search");
        let Plan::Send { picked, .. } = p else { panic!("expected the keyword digest, got {p:?}") };
        assert!(picked.iter().all(|r| r.source == "keywords"), "{picked:?}");
        // The ordinary case: one answer, used as it is.
        let (ask, asked) = model(vec![Ok("2｜水費繳費通知｜線上繳清｜無".into())]);
        let (search, searched) = mailbox();
        let (p, _, _) =
            pick_and_plan(Ok(Some(three())), now, &Record::default(), &Seen::default(), &tz(), Depth::Light, ask, search).await;
        let Plan::Send { text, .. } = p else { panic!("expected a digest, got {p:?}") };
        assert!(text.contains("水費繳費通知／線上繳清"), "{text}");
        assert_eq!((asked.lock().unwrap().len(), searched.lock().unwrap().len()), (1, 0));
    }

    /// The very first full read, with no full read on record, and its pick
    /// fails: the keyword digest covers the window, but the promotions in
    /// it were judged by nobody. The next read is full again and goes back
    /// for them — to where the failed read's own window began.
    #[test]
    fn a_first_full_read_that_was_not_judged_leaves_its_promotions_for_the_next() {
        let began = at(2026, 11, 2, 3, 30);
        let now = at(2026, 11, 2, 7, 30);
        let r = Record { attempted: Some(began), covered: Some(began), failure_told: None, full: None, promotions: None };
        assert_eq!(depth(now, &r, seven_thirty(), &tz()), Depth::Full);
        let (_, after, _) = plan(Ok(Some(three())), now, &r, &Seen::default(), &tz(), Depth::Full, Some(Err("timeout".into())));
        let after = after.unwrap();
        assert_eq!((after.covered, after.full, after.promotions), (Some(now), None, Some(began)));
        let next = now + Duration::hours(4);
        assert_eq!(depth(next, &after, seven_thirty(), &tz()), Depth::Full);
        let since = window_start(next, &after);
        assert_eq!(since, now, "fresh mail from the failed read on");
        assert_eq!(promotions_from(Depth::Full, next, &after, since), began, "promotions from the failed read's own start");
        // Failing again keeps the same start; a judged read ends it.
        let (_, again, _) = plan(Ok(Some(three())), next, &after, &Seen::default(), &tz(), Depth::Full, Some(Ok("亂".into())));
        assert_eq!(again.unwrap().promotions, Some(began));
        let (_, done, _) = plan(Ok(Some(three())), next, &after, &Seen::default(), &tz(), Depth::Full, Some(Ok("無".into())));
        assert_eq!(done.unwrap().promotions, Some(next));
    }

    /// A search may hand back mail this very read is judging — a promotion
    /// held since before the fresh window. It is not shown again as old
    /// mail; the rest of what the search found is.
    #[tokio::test]
    async fn mail_being_judged_is_not_shown_again_as_old_mail() {
        let now = at(2026, 11, 2, 7, 30);
        let (ask, asked) = model(vec![Ok("查｜通知".into()), Ok("無".into())]);
        let searched: Log = Default::default();
        let log = searched.clone();
        let search = move |q: String, more: usize| -> Found {
            log.lock().unwrap().push(format!("{q} +{more}"));
            Box::pin(async {
                Ok(Some(vec![three().remove(0), gmail("old", "Shop <a@shop.example>", "訂單確認", "商品 已出貨")]))
            })
        };
        // Two promotions held from before the fresh window ride with the read.
        let last_read = at(2026, 11, 2, 3, 30);
        let r = Record { covered: Some(last_read), ..full_at(at(2026, 11, 1, 7, 31)) };
        let earlier = (last_read - Duration::hours(2)).timestamp_millis();
        let mut items = three();
        items.push(MailItem { received_ms: earlier, ..promo("h1", "週末特價") });
        items.push(MailItem { received_ms: earlier + 1, ..promo("h2", "會員日") });
        let _ = pick_and_plan(Ok(Some(items)), now, &r, &Seen::default(), &tz(), Depth::Full, ask, search).await;
        assert_eq!(
            *searched.lock().unwrap(),
            vec!["通知 +2".to_string()],
            "run as asked, for two more than shown: the two held mails could be among the hits"
        );
        let asked = asked.lock().unwrap();
        let (_, found) = asked[1].split_once("== 查舊信的結果 ==").expect("the second ask shows what was found");
        assert!(found.contains("訂單確認"), "the old mail is shown: {found}");
        assert!(!found.contains("繳費通知"), "a candidate of this read is not old mail: {found}");
    }
}
