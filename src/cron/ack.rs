
use chrono::{DateTime, Duration, NaiveTime, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::cron::{taipei_offset, CronJob, Schedule};

/// Morning nudges go out at this Taipei time.
pub const MORNING: (u32, u32) = (8, 30);
/// A morning nudge closer than this to the original post waits a day (a
/// reminder posted at 07:00 is not "yesterday's").
pub const MIN_LEAD: Duration = Duration::hours(4);
/// ⏰ 晚點再說 posts again this much later…
pub const LATER: Duration = Duration::hours(2);
/// …unless that lands at or after this Taipei hour (or before [`MORNING`]),
/// then it waits for the morning.
pub const NIGHT_FROM_HOUR: u32 = 22;

/// Where a reminder stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AckState {
    /// Posted, nobody pressed a button yet.
    Pending,
    /// ⏰ pressed; [`ReminderAck::nudge_at`] is when it comes back.
    Later,
    /// Answered — ✅, 🚫 or one of the reminder's own options
    /// ([`ReminderAck::answer`] says which). Nothing more is posted.
    Done,
}

/// What kage knows about a posted one-time reminder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReminderAck {
    pub state: AckState,
    /// The last message carrying the buttons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i32>,
    /// When to post it again; `None` = never again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nudge_at: Option<DateTime<Utc>>,
    /// How many times kage posted it again.
    #[serde(default)]
    pub nudges: u8,
    /// Who pressed the last button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// When the last button was pressed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<DateTime<Utc>>,
    /// The label that was pressed, when it was not ✅ 做完了: [`DROPPED`] or
    /// one of the reminder's own options. A separate field rather than more
    /// [`AckState`]s so a schedule.yaml written by this version still loads
    /// in the previous one (which would refuse an unknown state).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
}

/// What 🚫 records as the answer.
pub const DROPPED: &str = "不做了";
/// A question carries at least this many options…
pub const MIN_PICKS: usize = 2;
/// …and at most this many.
pub const MAX_PICKS: usize = 4;
/// Longest option label, in characters — it has to fit on a phone button.
pub const MAX_PICK_CHARS: usize = 10;
/// Options whose labels add up to more than this go two per row.
pub const ROW_CHARS: usize = 16;

/// A button under a reminder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Done,
    Later,
    /// 🚫 不做了.
    Dropped,
    /// The reminder's own option number `0..MAX_PICKS`.
    Pick(u8),
}

/// What a press did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressed {
    Recorded,
    /// Already answered — nothing changed.
    AlreadyDone,
    /// The press names no button this reminder has (an option number past
    /// its list, or ✅／⏰／🚫 on a reminder with its own options) — nothing
    /// changed.
    Unknown,
}

/// Read `pick=`'s value (`收到了|還沒|不追了`) into option labels, or say in
/// Chinese why not — the text goes back to the agent that wrote it.
pub fn validate_picks(raw: &str) -> Result<Vec<String>, String> {
    if raw.contains(',') {
        return Err("選項裡不能有逗號（逗號是欄位的分隔），選項之間用 | 分開".to_string());
    }
    let picks: Vec<String> = raw.split('|').map(|p| p.trim().to_string()).collect();
    if raw.trim().is_empty() || picks.len() < MIN_PICKS || picks.len() > MAX_PICKS {
        return Err(format!("選項要 {MIN_PICKS} 到 {MAX_PICKS} 個，用 | 分開"));
    }
    for (i, p) in picks.iter().enumerate() {
        if p.is_empty() {
            return Err("有一個選項是空的".to_string());
        }
        if p.chars().count() > MAX_PICK_CHARS {
            return Err(format!("選項「{p}」太長，每個最多 {MAX_PICK_CHARS} 個字"));
        }
        if picks[..i].contains(p) {
            return Err(format!("選項「{p}」重複了"));
        }
    }
    Ok(picks)
}

/// Only one-time plain-text reminders get the buttons: a model report is not
/// a to-do, and a daily reminder comes back tomorrow by itself. A job without
/// an id cannot be named in a button.
pub fn wants_buttons(job: &CronJob) -> bool {
    job.notify_only
        && job.id.is_some()
        && job.maintenance.is_none()
        && job.pipeline.is_none()
        && matches!(job.schedule, Schedule::OnceAt(_))
}

/// The first Taipei [`MORNING`] at least [`MIN_LEAD`] after `now`.
pub fn next_morning(now: DateTime<Utc>) -> DateTime<Utc> {
    let tz = taipei_offset();
    let local = now.with_timezone(&tz);
    let at = NaiveTime::from_hms_opt(MORNING.0, MORNING.1, 0).expect("valid morning time");
    let mut day = local.date_naive();
    loop {
        let candidate = tz
            .from_local_datetime(&day.and_time(at))
            .single()
            .expect("fixed offset has no gaps")
            .with_timezone(&Utc);
        if candidate - now >= MIN_LEAD {
            return candidate;
        }
        day = day.succ_opt().expect("date in range");
    }
}

/// When ⏰ brings the reminder back.
pub fn later_at(now: DateTime<Utc>) -> DateTime<Utc> {
    let back = now + LATER;
    let hour = back.with_timezone(&taipei_offset()).hour();
    let morning_hour_reached = hour > MORNING.0
        || (hour == MORNING.0 && back.with_timezone(&taipei_offset()).minute() >= MORNING.1);
    if hour >= NIGHT_FROM_HOUR || !morning_hour_reached {
        next_morning(now)
    } else {
        back
    }
}

/// The record right after the reminder was posted.
pub fn on_posted(message_id: i32, now: DateTime<Utc>) -> ReminderAck {
    ReminderAck {
        state: AckState::Pending,
        message_id: Some(message_id),
        nudge_at: Some(next_morning(now)),
        nudges: 0,
        by: None,
        at: None,
        answer: None,
    }
}

/// Apply a button press. `picks` are the reminder's own options
/// ([`CronJob::picks`]); empty for a plain reminder.
pub fn press(ack: &mut ReminderAck, choice: Choice, picks: &[String], by: &str, now: DateTime<Utc>) -> Pressed {
    if ack.state == AckState::Done {
        return Pressed::AlreadyDone;
    }
    // What the press answers: `None` = ⏰ (not an answer yet).
    let answer = match choice {
        Choice::Pick(i) => match picks.get(usize::from(i)) {
            Some(label) => Some(Some(label.clone())),
            None => return Pressed::Unknown,
        },
        _ if !picks.is_empty() => return Pressed::Unknown,
        Choice::Done => Some(None),
        Choice::Dropped => Some(Some(DROPPED.to_string())),
        Choice::Later => None,
    };
    ack.by = Some(by.to_string());
    ack.at = Some(now);
    match answer {
        Some(answer) => {
            ack.state = AckState::Done;
            ack.nudge_at = None;
            ack.answer = answer;
        }
        None => {
            ack.state = AckState::Later;
            ack.nudge_at = Some(later_at(now));
        }
    }
    Pressed::Recorded
}

/// Is it time to post this reminder again?
pub fn due(ack: &ReminderAck, now: DateTime<Utc>) -> bool {
    ack.state != AckState::Done && ack.nudge_at.is_some_and(|t| t <= now)
}

/// The record after kage posted it again as `message_id`. A ⏰ comeback that
/// nobody answers gets one morning nudge; a morning nudge is the last.
pub fn after_repost(ack: &mut ReminderAck, message_id: i32, now: DateTime<Utc>) {
    let was_later = ack.state == AckState::Later;
    ack.state = AckState::Pending;
    ack.message_id = Some(message_id);
    ack.nudges = ack.nudges.saturating_add(1);
    ack.nudge_at = if was_later { Some(next_morning(now)) } else { None };
}

/// A repost that did not reach Telegram tries again after [`RETRY`] instead
/// of every scheduler tick.
pub fn after_failed_repost(ack: &mut ReminderAck, now: DateTime<Utc>) {
    ack.nudge_at = Some(now + RETRY);
}

/// See [`after_failed_repost`].
pub const RETRY: Duration = Duration::minutes(30);

/// The text of a repost. `picks` are the reminder's own options.
pub fn repost_text(original: &str, ack: &ReminderAck, picks: &[String]) -> String {
    match ack.state {
        AckState::Later => format!("⏰ 再提醒一次：\n{original}"),
        _ if !picks.is_empty() => format!("🔁 這則還沒有人選：\n{original}"),
        _ => format!("🔁 這則提醒還沒人按「做完了」：\n{original}"),
    }
}

/// The line appended under the reminder once a button is pressed.
pub fn pressed_line(ack: &ReminderAck) -> String {
    let tz = taipei_offset();
    let by = ack.by.as_deref().unwrap_or("有人");
    let at = ack.at.map(|t| t.with_timezone(&tz).format("%H:%M").to_string()).unwrap_or_default();
    match ack.state {
        AckState::Done => match ack.answer.as_deref() {
            None => format!("✅ {by} {at} 做完了"),
            Some(DROPPED) => format!("🚫 {by} {at} {DROPPED}"),
            Some(answer) => format!("☑️ {by} {at} 選了「{answer}」"),
        },
        AckState::Later => {
            let back = ack
                .nudge_at
                .map(|t| t.with_timezone(&tz).format("%m/%d %H:%M").to_string())
                .unwrap_or_default();
            format!("⏰ {by}：晚點再說（{back} 再提醒）")
        }
        AckState::Pending => String::new(),
    }
}

/// /joblist 📁 status of a fired reminder; `None` for jobs without buttons.
pub fn status_label(ack: Option<&ReminderAck>) -> Option<String> {
    let ack = ack?;
    let tz = taipei_offset();
    let at = |t: Option<DateTime<Utc>>| t.map(|t| t.with_timezone(&tz).format("%m/%d %H:%M").to_string()).unwrap_or_default();
    let who = format!("（{} {}）", ack.by.as_deref().unwrap_or("有人"), at(ack.at));
    Some(match ack.state {
        AckState::Done => match ack.answer.as_deref() {
            None => format!("✅ 做完了{who}"),
            Some(DROPPED) => format!("🚫 {DROPPED}{who}"),
            Some(answer) => format!("☑️ 選了「{answer}」{who}"),
        },
        AckState::Later => format!("⏰ 晚點再說（{} 再提醒）", at(ack.nudge_at)),
        AckState::Pending if ack.nudge_at.is_some() => format!("❔ 還沒按（{} 再提一次）", at(ack.nudge_at)),
        AckState::Pending => "❔ 還沒按".to_string(),
    })
}

/// What the agent that posted reminder `#id` is told about a press, as one
/// line for its `.pending-notices` (read at the top of its next turn). `None`
/// while nothing has been pressed. No model is involved: the line is the
/// record.
pub fn agent_notice(id: u32, message: &str, ack: &ReminderAck) -> Option<String> {
    let by = ack.by.as_deref().unwrap_or("有人");
    let pressed = match ack.state {
        AckState::Pending => return None,
        AckState::Done => format!("「{}」", ack.answer.as_deref().unwrap_or("做完了")),
        AckState::Later => {
            let back = ack
                .nudge_at
                .map(|t| t.with_timezone(&taipei_offset()).format("%m/%d %H:%M").to_string())
                .unwrap_or_default();
            format!("「晚點再說」（{back} 會再貼一次）")
        }
    };
    let flat: String = message.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
    let mut quote: String = flat.chars().take(NOTICE_QUOTE_CHARS).collect();
    if flat.chars().count() > NOTICE_QUOTE_CHARS {
        quote.push('…');
    }
    Some(format!(
        "{by}在提醒 #{id}「{quote}」按了{pressed}。這是按鈕回覆、kage 直接記下的；據此更新你的記錄，不用再問一次。"
    ))
}

/// How much of the reminder [`agent_notice`] quotes, in characters.
pub const NOTICE_QUOTE_CHARS: usize = 20;

const DONE_PREFIX: &str = "rmd:";
const LATER_PREFIX: &str = "rml:";
const DROPPED_PREFIX: &str = "rmx:";
const PICK_PREFIX: &str = "rmp:";

/// Button data for job `id`. Always a code — never a label — so it stays
/// inside Telegram's 64 bytes whatever the options say.
pub fn data(choice: Choice, id: u32) -> String {
    match choice {
        Choice::Done => format!("{DONE_PREFIX}{id}"),
        Choice::Later => format!("{LATER_PREFIX}{id}"),
        Choice::Dropped => format!("{DROPPED_PREFIX}{id}"),
        Choice::Pick(i) => format!("{PICK_PREFIX}{id}:{i}"),
    }
}

/// Parse a button's data.
pub fn from_data(data: &str) -> Option<(Choice, u32)> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(rest) = data.strip_prefix(PICK_PREFIX) {
        let (id, option) = rest.split_once(':')?;
        if !digits(id) || !digits(option) {
            return None;
        }
        let option: u8 = option.parse().ok()?;
        if usize::from(option) >= MAX_PICKS {
            return None;
        }
        return id.parse().ok().map(|id| (Choice::Pick(option), id));
    }
    let (choice, rest) = if let Some(r) = data.strip_prefix(DONE_PREFIX) {
        (Choice::Done, r)
    } else if let Some(r) = data.strip_prefix(LATER_PREFIX) {
        (Choice::Later, r)
    } else if let Some(r) = data.strip_prefix(DROPPED_PREFIX) {
        (Choice::Dropped, r)
    } else {
        return None;
    };
    if !digits(rest) {
        return None;
    }
    rest.parse().ok().map(|id| (choice, id))
}

/// The keyboard under reminder `id` as rows of `(label, data)`. Without
/// options: ✅／⏰／🚫 in one row. With options: those labels, in one row when
/// they are short ([`ROW_CHARS`]), otherwise two per row.
pub fn button_rows(id: u32, picks: &[String]) -> Vec<Vec<(String, String)>> {
    if picks.is_empty() {
        return vec![vec![
            ("✅ 做完了".to_string(), data(Choice::Done, id)),
            ("⏰ 晚點再說".to_string(), data(Choice::Later, id)),
            (format!("🚫 {DROPPED}"), data(Choice::Dropped, id)),
        ]];
    }
    let all: Vec<(String, String)> = picks
        .iter()
        .take(MAX_PICKS)
        .enumerate()
        .map(|(i, label)| (label.clone(), data(Choice::Pick(i as u8), id)))
        .collect();
    let total: usize = picks.iter().map(|p| p.chars().count()).sum();
    let per_row = if total <= ROW_CHARS { all.len() } else { 2 };
    all.chunks(per_row).map(<[_]>::to_vec).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tw(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(&format!("{s}+08:00")).unwrap().with_timezone(&Utc)
    }

    fn once(id: Option<u32>, notify: bool) -> CronJob {
        serde_yaml::from_str::<CronJob>(&format!(
            "{}name: r\nschedule: !once_at \"2026-10-25T09:00\"\nagent: 總管\nnotify_only: {notify}\nmessage: 繳費\n",
            id.map(|i| format!("id: {i}\n")).unwrap_or_default()
        ))
        .unwrap()
    }

    #[test]
    fn only_one_time_plain_reminders_with_an_id_get_buttons() {
        assert!(wants_buttons(&once(Some(7), true)));
        assert!(!wants_buttons(&once(None, true)), "no id → nothing to name in a button");
        assert!(!wants_buttons(&once(Some(7), false)), "a model turn is not a to-do");
        let mut daily = once(Some(7), true);
        daily.schedule = Schedule::DailyAt("09:00".into());
        assert!(!wants_buttons(&daily), "a daily reminder comes back by itself");
    }

    #[test]
    fn next_morning_is_the_first_0830_at_least_four_hours_away() {
        assert_eq!(next_morning(tw("2026-10-25T21:00:00")), tw("2026-10-26T08:30:00"));
        assert_eq!(next_morning(tw("2026-10-25T01:00:00")), tw("2026-10-25T08:30:00"), "posted at 1am → same morning");
        assert_eq!(next_morning(tw("2026-10-25T05:00:00")), tw("2026-10-26T08:30:00"), "too close → a day later");
        assert_eq!(next_morning(tw("2026-10-25T09:00:00")), tw("2026-10-26T08:30:00"));
    }

    #[test]
    fn later_is_two_hours_unless_that_is_night() {
        assert_eq!(later_at(tw("2026-10-25T10:00:00")), tw("2026-10-25T12:00:00"));
        assert_eq!(later_at(tw("2026-10-25T20:30:00")), tw("2026-10-26T08:30:00"), "22:30 is night");
        assert_eq!(later_at(tw("2026-10-25T01:00:00")), tw("2026-10-25T08:30:00"), "03:00 is night");
        assert_eq!(later_at(tw("2026-10-25T06:30:00")), tw("2026-10-25T08:30:00"), "08:30 on the dot is fine");
    }

    #[test]
    fn unpressed_reminder_comes_back_once_next_morning_then_stops() {
        let posted = tw("2026-10-25T21:00:00");
        let mut ack = on_posted(100, posted);
        assert_eq!(ack.state, AckState::Pending);
        assert!(!due(&ack, tw("2026-10-26T08:29:00")));
        assert!(due(&ack, tw("2026-10-26T08:30:00")));
        after_repost(&mut ack, 101, tw("2026-10-26T08:30:00"));
        assert_eq!(ack.message_id, Some(101));
        assert_eq!(ack.nudges, 1);
        assert_eq!(ack.nudge_at, None, "a morning nudge is the last");
        assert!(!due(&ack, tw("2026-10-30T08:30:00")));
    }

    #[test]
    fn later_comes_back_then_gets_one_morning_nudge() {
        let mut ack = on_posted(100, tw("2026-10-25T10:00:00"));
        assert_eq!(press(&mut ack, Choice::Later, &[], "小藍", tw("2026-10-25T10:05:00")), Pressed::Recorded);
        assert_eq!(ack.state, AckState::Later);
        assert_eq!(ack.nudge_at, Some(tw("2026-10-25T12:05:00")));
        assert!(due(&ack, tw("2026-10-25T12:05:00")));
        assert!(repost_text("繳費", &ack, &[]).starts_with("⏰"));
        after_repost(&mut ack, 101, tw("2026-10-25T12:05:00"));
        assert_eq!(ack.state, AckState::Pending);
        assert_eq!(ack.nudge_at, Some(tw("2026-10-26T08:30:00")));
        assert!(repost_text("繳費", &ack, &[]).starts_with("🔁"));
    }

    #[test]
    fn done_records_who_and_stops_every_nudge() {
        let mut ack = on_posted(100, tw("2026-10-25T10:00:00"));
        assert_eq!(press(&mut ack, Choice::Done, &[], "管理員", tw("2026-10-25T10:07:00")), Pressed::Recorded);
        assert_eq!(ack.state, AckState::Done);
        assert_eq!(ack.by.as_deref(), Some("管理員"));
        assert!(!due(&ack, tw("2026-10-30T08:30:00")));
        assert_eq!(pressed_line(&ack), "✅ 管理員 10:07 做完了");
        assert_eq!(press(&mut ack, Choice::Later, &[], "小藍", tw("2026-10-25T11:00:00")), Pressed::AlreadyDone);
        assert_eq!(ack.by.as_deref(), Some("管理員"), "a late ⏰ does not undo ✅");
    }

    #[test]
    fn a_failed_repost_waits_instead_of_retrying_every_tick() {
        let mut ack = on_posted(100, tw("2026-10-25T21:00:00"));
        let now = tw("2026-10-26T08:30:00");
        after_failed_repost(&mut ack, now);
        assert!(!due(&ack, tw("2026-10-26T08:31:00")));
        assert!(due(&ack, tw("2026-10-26T09:00:00")));
        assert_eq!(ack.nudges, 0, "nothing was posted");
    }

    #[test]
    fn joblist_status_reads_each_state() {
        assert_eq!(status_label(None), None);
        let mut ack = on_posted(1, tw("2026-10-25T21:00:00"));
        assert_eq!(status_label(Some(&ack)).unwrap(), "❔ 還沒按（10/26 08:30 再提一次）");
        press(&mut ack, Choice::Later, &[], "小藍", tw("2026-10-25T21:01:00"));
        assert_eq!(status_label(Some(&ack)).unwrap(), "⏰ 晚點再說（10/26 08:30 再提醒）");
        press(&mut ack, Choice::Done, &[], "小藍", tw("2026-10-26T07:00:00"));
        assert_eq!(status_label(Some(&ack)).unwrap(), "✅ 做完了（小藍 10/26 07:00）");
    }

    #[test]
    fn button_data_round_trips_and_rejects_junk() {
        for c in [Choice::Done, Choice::Later, Choice::Dropped, Choice::Pick(0), Choice::Pick(3)] {
            assert_eq!(from_data(&data(c, 423)), Some((c, 423)));
        }
        assert_eq!(from_data("rmd:"), None);
        assert_eq!(from_data("rmd:4x"), None);
        assert_eq!(from_data("lku:abc"), None);
        assert_eq!(from_data("rmp:423"), None, "a pick needs its option number");
        assert_eq!(from_data("rmp:423:"), None);
        assert_eq!(from_data("rmp:423:x"), None);
        assert_eq!(from_data("rmp::1"), None);
        assert_eq!(from_data("rmp:423:4"), None, "only options 0..=3 exist");
        assert_eq!(from_data("rmx:42x"), None);
        assert_eq!(from_data("rmd:+5"), None, "an id is digits, not a signed number");
        assert_eq!(from_data("rmp:+5:1"), None, "a bad id is refused even when the option is fine");
        assert_eq!(from_data("rmp:5:+1"), None, "a bad option is refused even when the id is fine");
    }

    fn picks(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|l| l.to_string()).collect()
    }

    /// Telegram refuses callback data over 64 bytes; ours is a code, never
    /// the label, so the longest possible one is still short.
    #[test]
    fn button_data_fits_telegram_at_the_largest_id() {
        for c in [Choice::Done, Choice::Later, Choice::Dropped, Choice::Pick(3)] {
            let d = data(c, u32::MAX);
            assert!(d.len() <= 64, "{d} is {} bytes", d.len());
            assert_eq!(from_data(&d), Some((c, u32::MAX)));
        }
        let long = picks(&["一二三四五六七八九十", "甲乙丙丁戊己庚辛壬癸", "子丑寅卯辰巳午未申酉", "東南西北中發白春夏秋"]);
        for row in button_rows(u32::MAX, &long) {
            for (_, d) in row {
                assert!(d.len() <= 64);
            }
        }
    }

    #[test]
    fn a_plain_reminder_gets_three_buttons_and_a_question_gets_its_own() {
        let rows = button_rows(5, &[]);
        assert_eq!(rows.len(), 1);
        let labels: Vec<&str> = rows[0].iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, ["✅ 做完了", "⏰ 晚點再說", "🚫 不做了"]);
        assert_eq!(from_data(&rows[0][2].1), Some((Choice::Dropped, 5)));

        let rows = button_rows(5, &picks(&["收到了", "還沒", "不追了"]));
        let flat: Vec<(String, String)> = rows.into_iter().flatten().collect();
        assert_eq!(flat.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(), ["收到了", "還沒", "不追了"]);
        for (i, (_, d)) in flat.iter().enumerate() {
            assert_eq!(from_data(d), Some((Choice::Pick(i as u8), 5)), "button {i} must name option {i}");
        }
    }

    #[test]
    fn short_options_share_a_row_and_long_ones_go_two_per_row() {
        assert_eq!(button_rows(1, &picks(&["有", "沒有"])).len(), 1);
        let long = picks(&["已經收到退款了", "還沒有收到", "不想追這件了"]);
        let rows = button_rows(1, &long);
        assert_eq!(rows.iter().map(Vec::len).collect::<Vec<_>>(), [2, 1]);
        let exactly = picks(&["一二三四五六七八", "一二三四五六七捌"]);
        assert_eq!(button_rows(1, &exactly).len(), 1, "{ROW_CHARS} characters still fit one row");
        let over = picks(&["一二三四五六七八", "一二三四五六七八九"]);
        assert_eq!(button_rows(1, &over).len(), 1, "two options are one row either way");
        let over3 = picks(&["一二三四五六", "一二三四五陸", "一二三四五"]);
        assert_eq!(button_rows(1, &over3).len(), 2, "17 characters over three options wrap");
    }

    #[test]
    fn dropping_a_reminder_records_who_and_never_posts_it_again() {
        let mut ack = on_posted(100, tw("2026-10-25T21:00:00"));
        assert_eq!(press(&mut ack, Choice::Dropped, &[], "管理員", tw("2026-10-25T21:07:00")), Pressed::Recorded);
        assert_eq!(ack.state, AckState::Done);
        assert_eq!(ack.answer.as_deref(), Some("不做了"));
        assert_eq!(ack.nudge_at, None);
        assert!(!due(&ack, tw("2026-10-26T08:30:00")), "不做了 → no morning nudge");
        assert!(!due(&ack, tw("2026-11-30T08:30:00")));
        assert_eq!(pressed_line(&ack), "🚫 管理員 21:07 不做了");
        assert_eq!(status_label(Some(&ack)).unwrap(), "🚫 不做了（管理員 10/25 21:07）");
        assert_eq!(press(&mut ack, Choice::Done, &[], "小藍", tw("2026-10-26T09:00:00")), Pressed::AlreadyDone);
        assert_eq!(ack.answer.as_deref(), Some("不做了"), "a late ✅ does not rewrite the answer");
        assert_eq!(ack.by.as_deref(), Some("管理員"));
    }

    #[test]
    fn picking_an_option_records_which_one_who_and_when() {
        let opts = picks(&["收到了", "還沒", "不追了"]);
        let mut ack = on_posted(100, tw("2026-10-25T10:00:00"));
        assert_eq!(press(&mut ack, Choice::Pick(1), &opts, "小藍", tw("2026-10-25T10:07:00")), Pressed::Recorded);
        assert_eq!(ack.state, AckState::Done);
        assert_eq!(ack.answer.as_deref(), Some("還沒"));
        assert_eq!(ack.by.as_deref(), Some("小藍"));
        assert_eq!(ack.at, Some(tw("2026-10-25T10:07:00")));
        assert!(!due(&ack, tw("2026-10-30T08:30:00")));
        assert_eq!(pressed_line(&ack), "☑️ 小藍 10:07 選了「還沒」");
        assert_eq!(status_label(Some(&ack)).unwrap(), "☑️ 選了「還沒」（小藍 10/25 10:07）");
        assert_eq!(press(&mut ack, Choice::Pick(0), &opts, "管理員", tw("2026-10-25T10:08:00")), Pressed::AlreadyDone);
        assert_eq!(ack.answer.as_deref(), Some("還沒"), "the first answer stands");
    }

    #[test]
    fn a_press_that_names_no_button_on_the_message_changes_nothing() {
        let opts = picks(&["有", "沒有"]);
        let fresh = on_posted(100, tw("2026-10-25T10:00:00"));
        let now = tw("2026-10-25T10:07:00");
        let mut ack = fresh.clone();
        assert_eq!(press(&mut ack, Choice::Pick(2), &opts, "小藍", now), Pressed::Unknown, "option 2 of 2");
        assert_eq!(ack, fresh);
        assert_eq!(press(&mut ack, Choice::Pick(0), &[], "小藍", now), Pressed::Unknown, "a plain reminder has no options");
        assert_eq!(ack, fresh);
        for stale in [Choice::Done, Choice::Later, Choice::Dropped] {
            assert_eq!(press(&mut ack, stale, &opts, "小藍", now), Pressed::Unknown, "a question only takes its own options");
            assert_eq!(ack, fresh);
        }
    }

    #[test]
    fn an_unanswered_question_comes_back_once_with_its_own_wording() {
        let opts = picks(&["有", "沒有"]);
        let ack = on_posted(100, tw("2026-10-25T21:00:00"));
        assert!(due(&ack, tw("2026-10-26T08:30:00")));
        assert_eq!(repost_text("退款收到了嗎？", &ack, &opts), "🔁 這則還沒有人選：\n退款收到了嗎？");
        assert_eq!(repost_text("繳費", &ack, &[]), "🔁 這則提醒還沒人按「做完了」：\n繳費");
    }

    #[test]
    fn options_must_be_two_to_four_short_distinct_labels() {
        assert_eq!(validate_picks("收到了|還沒|不追了").unwrap(), picks(&["收到了", "還沒", "不追了"]));
        assert_eq!(validate_picks(" 有 | 沒有 ").unwrap(), picks(&["有", "沒有"]), "spaces around a label are dropped");
        assert_eq!(validate_picks("一|二|三|四").unwrap().len(), 4);
        assert!(validate_picks("只有一個").is_err());
        assert!(validate_picks("一|二|三|四|五").is_err());
        assert!(validate_picks("有|有").is_err(), "the same label twice cannot be told apart");
        assert!(validate_picks("有||沒有").is_err(), "an empty label is a blank button");
        assert!(validate_picks("有,沒有|算了").is_err(), "a comma splits the marker");
        assert!(validate_picks("一二三四五六七八九十|好").is_ok(), "{MAX_PICK_CHARS} characters is the longest label");
        assert!(validate_picks("一二三四五六七八九十一|好").is_err());
        assert!(validate_picks("").is_err());
    }

    #[test]
    fn the_agent_is_told_what_was_pressed_in_one_line() {
        let opts = picks(&["收到了", "還沒"]);
        let mut ack = on_posted(100, tw("2026-10-25T10:00:00"));
        assert_eq!(agent_notice(669, "退款收到了嗎？", &ack), None, "nothing pressed, nothing to tell");
        press(&mut ack, Choice::Pick(0), &opts, "管理員", tw("2026-10-25T10:07:00"));
        let line = agent_notice(669, "退款收到了嗎？", &ack).unwrap();
        assert!(line.starts_with("管理員在提醒 #669「退款收到了嗎？」按了「收到了」"), "{line}");
        assert!(!line.contains('\n'), "one notice, one line");

        let mut done = on_posted(100, tw("2026-10-25T10:00:00"));
        press(&mut done, Choice::Done, &[], "小藍", tw("2026-10-25T10:07:00"));
        assert!(agent_notice(7, "繳費", &done).unwrap().starts_with("小藍在提醒 #7「繳費」按了「做完了」"));

        let mut dropped = on_posted(100, tw("2026-10-25T10:00:00"));
        press(&mut dropped, Choice::Dropped, &[], "小藍", tw("2026-10-25T10:07:00"));
        assert!(agent_notice(7, "繳費", &dropped).unwrap().contains("按了「不做了」"));

        let mut later = on_posted(100, tw("2026-10-25T10:00:00"));
        press(&mut later, Choice::Later, &[], "小藍", tw("2026-10-25T10:07:00"));
        let line = agent_notice(7, "繳費", &later).unwrap();
        assert!(line.contains("按了「晚點再說」") && line.contains("10/25 12:07"), "{line}");

        let long = "一二三四五六七八九十一二三四五六七八九十一二三\n第二行";
        let line = agent_notice(7, long, &done).unwrap();
        assert!(line.contains("「一二三四五六七八九十一二三四五六七八九十…」"), "the reminder is quoted by its first 20 characters: {line}");

        for line_break in ['\n', '\r'] {
            let line = agent_notice(7, &format!("繳費{line_break}帶單子"), &done).unwrap();
            assert!(line.contains("「繳費 帶單子」"), "{line:?}");
        }

        let exact = "一二三四五六七八九十一二三四五六七八九十";
        assert_eq!(exact.chars().count(), NOTICE_QUOTE_CHARS);
        let line = agent_notice(7, exact, &done).unwrap();
        assert!(line.contains(&format!("「{exact}」")) && !line.contains('…'), "{line}");
    }

    #[test]
    fn answers_stay_out_of_schedule_yaml_until_there_is_one() {
        let mut job = once(Some(7), true);
        job.ack = Some(on_posted(100, tw("2026-10-25T21:00:00")));
        let yaml = serde_yaml::to_string(&job).unwrap();
        assert!(!yaml.contains("answer"), "a plain ✅ record serializes as before: {yaml}");
        assert!(!yaml.contains("picks"), "a reminder without options serializes as before: {yaml}");
        job.picks = picks(&["有", "沒有"]);
        press(job.ack.as_mut().unwrap(), Choice::Pick(1), &picks(&["有", "沒有"]), "小藍", tw("2026-10-25T21:05:00"));
        let back: CronJob = serde_yaml::from_str(&serde_yaml::to_string(&job).unwrap()).unwrap();
        assert_eq!(back.picks, job.picks);
        assert_eq!(back.ack.unwrap().answer.as_deref(), Some("沒有"));
    }

    #[test]
    fn ack_round_trips_in_schedule_yaml_and_stays_absent_by_default() {
        let mut job = once(Some(7), true);
        let plain = serde_yaml::to_string(&job).unwrap();
        assert!(!plain.contains("ack"), "legacy jobs serialize unchanged");
        job.ack = Some(on_posted(100, tw("2026-10-25T21:00:00")));
        let back: CronJob = serde_yaml::from_str(&serde_yaml::to_string(&job).unwrap()).unwrap();
        assert_eq!(back.ack, job.ack);
    }
}
