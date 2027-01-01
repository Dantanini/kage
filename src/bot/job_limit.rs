//! How long a turn started by a schedule may run.
//!
//! A conversation has a person waiting for it and runs for
//! [`crate::bot::turn_control::TURN_LIMIT`]. A scheduled turn has nobody
//! waiting, so it starts with less ([`DEFAULT`]) and the job can ask for
//! another amount: `limit=3h` in the `[KAGE_SCHEDULE: …]` marker,
//! `limit_minutes: 180` in schedule.yaml.
//!
//! The scheduler runs the turn inside
//! [`crate::bot::turn_control::with_limit`]; every dispatcher asks
//! [`crate::bot::turn_control::limit_or`] before it starts its clock
//! (`Vendor::job_limit`), so the number holds whichever model the agent is on.
//!
//! Only lengths live here. What happens when the time is up is the clock's
//! business and the same as in a conversation.

use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::bot::turn_control::{EXTENSION, GRACE};

/// What a scheduled turn gets when the job does not say, and what kage gives a
/// model it asks on its own (a calendar change, the typesetting of a report).
pub const DEFAULT: Duration = Duration::from_secs(60 * 60);
/// The least a job may ask for: what a turn that is still working gets on top
/// each time its limit comes up.
pub const MIN: Duration = Duration::from_secs(10 * 60);
/// The most a job may ask for: how long a permission card waits for a person.
pub const MAX: Duration = Duration::from_secs(12 * 60 * 60);

/// `minutes` as a limit, when it is one a job may ask for.
pub fn accepted(minutes: u64) -> Option<Duration> {
    let limit = Duration::from_secs(minutes.checked_mul(60)?);
    (MIN..=MAX).contains(&limit).then_some(limit)
}

/// Minutes in `30m`, `2h` or `1h30m`; `None` for anything else.
fn minutes_in(raw: &str) -> Option<u64> {
    let (hours, rest) = match raw.split_once('h') {
        Some((hours, rest)) => (hours.parse::<u64>().ok()?, rest),
        None => (0, raw),
    };
    let minutes = match rest {
        "" if raw.ends_with('h') => 0,
        _ => rest.strip_suffix('m')?.parse::<u64>().ok()?,
    };
    hours.checked_mul(60)?.checked_add(minutes)
}

/// Read a limit as written in the marker. `Ok` = minutes; `Err` = why not, in
/// words for the agent. Never rounded to something close: an agent that asked
/// for a time kage will not give has to hear it.
pub fn parse(raw: &str) -> Result<u32, String> {
    let raw = raw.trim();
    let minutes = minutes_in(&raw.to_ascii_lowercase()).ok_or_else(|| format!("看不懂「{raw}」"))?;
    match accepted(minutes) {
        Some(_) => u32::try_from(minutes).map_err(|e| e.to_string()),
        None => Err(format!("「{raw}」不在 {}到 {}之間", in_words(MIN), in_words(MAX))),
    }
}

/// How to write a limit, for the note about one that was refused.
pub fn how_to_write() -> String {
    format!(
        "`[KAGE_SCHEDULE: in=5m, limit=3h, do=…]`，收 `30m`、`2h`、`1h30m` 這種寫法，{}到 {}，放在 do= 前面；不寫就是 {}",
        in_words(MIN),
        in_words(MAX),
        in_words(DEFAULT),
    )
}

/// Does `text` start with a length of time, one kage would give or not: `3h`,
/// `3d`, `1.5 hours`, `三小時`? A bare number is not one, nor is a number of
/// something else (`50 筆`, `100MB`).
pub fn reads_as_time(text: &str) -> bool {
    const WORDS: [&str; 21] = [
        "h", "hr", "hrs", "hour", "hours", "m", "min", "mins", "minute", "minutes", "s", "sec", "secs", "second",
        "seconds", "d", "day", "days", "w", "week", "weeks",
    ];
    const ZH: [&str; 9] = ["小時", "個小時", "鐘頭", "個鐘頭", "分", "秒", "天", "日", "週"];
    let text = text.trim_start().to_ascii_lowercase();
    let after = text.trim_start_matches(|c: char| c.is_ascii_digit() || ".一二兩三四五六七八九十半".contains(c));
    if after.len() == text.len() {
        return false;
    }
    let unit = after.trim_start();
    let word: String = unit.chars().take_while(char::is_ascii_alphabetic).collect();
    WORDS.contains(&word.as_str()) || ZH.iter().any(|z| unit.starts_with(z))
}

/// The marker's own spelling: `3h`, `30m`, `1h30m`.
pub fn spelled(limit: Duration) -> String {
    let minutes = limit.as_secs() / 60;
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h{m}m"),
    }
}

/// For people: 3 小時, 30 分鐘, 1 小時 30 分鐘.
pub fn in_words(limit: Duration) -> String {
    let minutes = limit.as_secs() / 60;
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} 分鐘"),
        (h, 0) => format!("{h} 小時"),
        (h, m) => format!("{h} 小時 {m} 分鐘"),
    }
}

/// What a limit is put on, for the line that tells the model about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timed {
    /// The one turn of an ordinary job.
    Turn,
    /// One stage of a pipeline.
    Stage,
    /// The answer of an agent the job asked.
    Answer,
    /// One go at an item of a work list. A list runs on its own for hours and
    /// has no card to ask on: at the limit the turn stops, and the list's own
    /// rules decide about another go.
    Item,
}

/// The line a scheduled turn starts with: how long it has, until when, what
/// happens then, and what to do with work that will not fit. `now` is when
/// the turn starts.
pub fn prompt_line(timed: Timed, limit: Duration, now: DateTime<Utc>) -> String {
    let tz = crate::cron::taipei_offset();
    let start = now.with_timezone(&tz);
    let end = start + chrono::Duration::from_std(limit).unwrap_or_default();
    let day = if end.date_naive() == start.date_naive() { "" } else { "隔天 " };
    let until = format!("{}，到 {day}{}", in_words(limit), end.format("%H:%M"));
    let when_up = format!(
        "到時還在動（有輸出、工具或子代理在跑）就多給 {}；沒動靜會先問，{}內沒人按就停",
        in_words(EXTENSION),
        in_words(GRACE),
    );
    let line = match timed {
        Timed::Turn => format!(
            "這一輪的時限是 {until}。{when_up}。做不完就先交已完成的，剩下的自己排下一輪；\
             下一輪要更久，排的時候寫 `limit=3h`（{}到 {}，不寫就是 {}）。",
            in_words(MIN),
            in_words(MAX),
            in_words(DEFAULT),
        ),
        Timed::Stage => format!("這個階段的時限是 {until}。{when_up}。做不完就先交已完成的，並寫明還缺什麼。"),
        Timed::Answer => format!("這次回答的時限是 {until}。{when_up}。做不完就先答已經確定的，並寫明還缺什麼。"),
        Timed::Item => format!(
            "這一次的時限是 {until}，到了直接停。做不完就先把做好的存檔，\
             回覆裡單獨一行寫 `[{}: 做到哪、還缺什麼]` 再結束；驗證沒過會帶著這行再派一次。",
            crate::cron::worklist::NOTE_MARKER,
        ),
    };
    format!("【時限】{line}\n\n")
}

/// The `limit_minutes` line in the field list the `/job` turn gets.
pub fn yaml_field_help() -> String {
    format!(
        "- `limit_minutes`（選填）：叫醒的回合最多跑幾分鐘，只寫數字，{} 到 {}，缺省 {}；\
         pipeline 是每個 stage 各自的時限",
        MIN.as_secs() / 60,
        MAX.as_secs() / 60,
        DEFAULT.as_secs() / 60,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: u64 = 60;
    const HOUR: u64 = 3600;

    /// The numbers are the requirement; everything else here is worked out
    /// from them.
    #[test]
    fn an_hour_unless_the_job_says_from_ten_minutes_to_twelve_hours() {
        assert_eq!(DEFAULT, Duration::from_secs(HOUR));
        assert_eq!(MIN, Duration::from_secs(10 * MINUTE));
        assert_eq!(MAX, Duration::from_secs(12 * HOUR));
        assert!(DEFAULT < crate::bot::turn_control::TURN_LIMIT, "a conversation gets longer");
    }

    #[test]
    fn hours_minutes_and_both_are_read() {
        for (raw, minutes) in [
            ("30m", 30),
            ("2h", 120),
            ("1h30m", 90),
            ("90m", 90),
            (" 3H ", 180),
            ("10m", 10),
            ("12h", 720),
            ("11h60m", 720),
        ] {
            assert_eq!(parse(raw), Ok(minutes), "{raw}");
        }
    }

    #[test]
    fn anything_else_is_refused_with_the_reason_never_rounded() {
        for raw in ["", "h", "m", "3", "3 hours", "1.5h", "三小時", "30m1h", "1h30", "2h-5m", "-1h", "1hm", "1d", "99999999999999999999h", "307445734561825861h"] {
            let why = parse(raw).unwrap_err();
            assert!(why.contains("看不懂"), "{raw}: {why}");
        }
        for raw in ["9m", "0m", "0h", "12h1m", "13h", "721m", "100h"] {
            let why = parse(raw).unwrap_err();
            assert!(why.contains(raw) && why.contains("10 分鐘") && why.contains("12 小時"), "{raw}: {why}");
        }
    }

    #[test]
    fn what_kage_writes_reads_back_as_the_same_limit() {
        for minutes in [10, 45, 60, 61, 90, 180, 720] {
            let limit = accepted(minutes).unwrap();
            assert_eq!(parse(&spelled(limit)).map(u64::from), Ok(minutes), "{}", spelled(limit));
        }
        assert_eq!(spelled(Duration::from_secs(90 * MINUTE)), "1h30m");
        assert_eq!(in_words(Duration::from_secs(90 * MINUTE)), "1 小時 30 分鐘");
        assert_eq!(in_words(Duration::from_secs(3 * HOUR)), "3 小時");
        assert_eq!(in_words(Duration::from_secs(30 * MINUTE)), "30 分鐘");
    }

    #[test]
    fn a_time_is_told_from_a_number() {
        for text in ["3h", "3H", "1h30m", " 3d", "1.5 hours", "90min, 再回報", "3小時", "三小時", "半小時", "45 分鐘", "2 個小時", "10 days"] {
            assert!(reads_as_time(text), "{text}");
        }
        for text in ["", "50", "50 抓下一頁", "50 筆", "100MB", "all", "hours", "小時", "50, 再整理"] {
            assert!(!reads_as_time(text), "{text}");
        }
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn the_prompt_line_says_how_long_until_when_and_what_happens_then() {
        let now = at("2026-01-05T01:35:00Z"); // 09:35 台北
        for timed in [Timed::Turn, Timed::Stage, Timed::Answer, Timed::Item] {
            let line = prompt_line(timed, Duration::from_secs(3 * HOUR), now);
            assert!(line.starts_with("【時限】") && line.ends_with("\n\n"), "{line}");
            assert!(line.contains("3 小時，到 12:35"), "Taipei time: {line}");
            assert!(line.contains("做不完"), "{line}");
        }
        let line = prompt_line(Timed::Turn, DEFAULT, now);
        assert!(line.contains("1 小時，到 10:35"), "{line}");
        assert!(line.contains("多給 10 分鐘") && line.contains("1 分鐘內沒人按就停"), "{line}");
        assert!(line.contains("已完成的") && line.contains("`limit=3h`（10 分鐘到 12 小時，不寫就是 1 小時）"), "{line}");
        // These cannot book anything: no marker they would write for nothing.
        for timed in [Timed::Stage, Timed::Answer, Timed::Item] {
            assert!(!prompt_line(timed, DEFAULT, now).contains("limit="));
        }
        // A work list has no card: the line must not promise more time.
        let item = prompt_line(Timed::Item, DEFAULT, now);
        assert!(item.contains("直接停") && !item.contains("多給"), "{item}");
        assert!(item.contains("[KAGE_WORK_NOTE: "), "{item}");
    }

    #[test]
    fn a_limit_past_midnight_says_so() {
        let line = prompt_line(Timed::Turn, Duration::from_secs(2 * HOUR), at("2026-01-05T15:30:00Z"));
        assert!(line.contains("到 隔天 01:30"), "{line}");
    }

    #[test]
    fn the_yaml_field_is_in_minutes() {
        let help = yaml_field_help();
        assert!(help.contains("`limit_minutes`") && help.contains("10 到 720") && help.contains("缺省 60"), "{help}");
        // What the field list teaches is what the schedule reads.
        let job = |minutes: u64| {
            serde_yaml::from_str::<crate::cron::CronJob>(&format!(
                "name: j\nschedule: !daily_at \"08:00\"\nagent: a\nprompt: p\nlimit_minutes: {minutes}\n"
            ))
            .unwrap()
        };
        assert_eq!(crate::cron::own_limit(&job(720)), Some(MAX));
        assert_eq!(crate::cron::own_limit(&job(10)), Some(MIN));
        assert_eq!(crate::cron::own_limit(&job(9)), None);
    }

    /// Call site: the turn that writes schedule.yaml is told about the field.
    #[test]
    fn the_job_turn_is_told_about_the_field() {
        let src = include_str!("teloxide_runner.rs");
        let code: String = src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap()]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .map(|l| format!("{l}\n"))
            .collect();
        let turn = &code[code.find("async fn run_job_turn(").expect("the /job turn")..];
        let turn = &turn[..turn.find("\n}\n").unwrap()];
        let fields = turn.find("## YAML 欄位說明").expect("field list");
        let slot = turn.find(&["{limit_", "field}"].concat()).expect("the field list has no limit_minutes line");
        let list_ends = turn.find("## pipeline（選填）").unwrap();
        assert!(fields < slot && slot < list_ends, "in the field list");
        assert!(turn.contains(&["limit_field = crate::bot::job_limit::", "yaml_field_help(),"].concat()));
    }
}
