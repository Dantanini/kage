
use chrono::{DateTime, Duration as ChronoDuration, Utc};

pub const MAX_PENDING_PER_AGENT: usize = 50;

/// Nothing sooner than this. A one-minute follow-up is not a follow-up, it is
/// the same turn split in two, and it would bill a fresh session for work that
/// belonged in the streamed reply.
pub const MIN_DELAY: ChronoDuration = ChronoDuration::minutes(5);


/// A follow-up an agent asked for: either a turn (`do=`) or a line of text
/// (`say=`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfScheduleRequest {
    /// When to run it (UTC), already clamped to the allowed window.
    pub at: DateTime<Utc>,
    /// `do=`: what the agent told its future self to do. `say=`: the exact
    /// text to post.
    pub instruction: String,
    pub notify_only: bool,
    /// `for=#code`: the calendar event this prepares for, as written.
    pub link_code: Option<String>,
    /// That event, once resolved against kage's copy (see [`resolve_links`]).
    pub linked: Option<crate::calendar::EventLink>,
    pub cancel: Option<u32>,
    pub tier: Option<crate::bot::job_tier::JobTier>,
    /// `model=same` — the woken turn runs on the model the agent is on in its
    /// conversation, whatever the tier is set to. Ignored for `say=`.
    pub same_model: bool,
    /// `limit=3h`, in minutes: how long the woken turn may run. `None` =
    /// [`crate::bot::job_limit::DEFAULT`]. Only with `do=`.
    pub limit_minutes: Option<u32>,
    pub picks: Vec<String>,
    /// `wait=file:/x`, `wait=idle:<agent>`, `wait=job:#12` (repeatable):
    /// kage checks these when the job comes due and, while any
    /// fails, moves it five minutes later without waking a model (see
    /// [`crate::cron::ready`]). Empty = fire on time, as before.
    pub wait: Vec<crate::cron::ready::WaitCond>,
}

impl SelfScheduleRequest {
    /// A cancellation of job `#id`.
    pub fn cancel_of(id: u32, now: DateTime<Utc>) -> Self {
        Self {
            at: now,
            instruction: String::new(),
            notify_only: false,
            link_code: None,
            linked: None,
            cancel: Some(id),
            picks: Vec::new(),
            tier: None,
            same_model: false,
            limit_minutes: None,
            wait: Vec::new(),
        }
    }
}

/// Why a marker was rejected. Surfaced to the agent so it can correct itself
/// rather than silently losing the follow-up it believed it had booked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleReject {
    /// Neither `in=` nor `at=` parsed.
    BadTime(String),
    /// `do=` was missing or empty — a job with no instruction would wake the
    /// agent with nothing to do and cost a turn to discover that.
    NoInstruction,
    /// Already at [`MAX_PENDING_PER_AGENT`].
    TooMany,
    /// `for=#code` named no event kage can find.
    UnknownEvent {
        /// The code as written.
        code: String,
        /// Why it did not resolve.
        why: String,
    },
    /// `tier=` with something other than 輕／中／重.
    BadTier(String),
    /// `model=` with something other than `same`.
    BadModel(String),
    /// `limit=` that is not a time kage gives a turn; the text says why.
    BadLimit(String),
    /// `pick=` that cannot become buttons; the text says why.
    BadPick(String),
    /// `wait=` that kage cannot check; the text says why.
    BadWait(String),
    /// `[KAGE_UNSCHEDULE]` without a readable job number.
    BadCancel(String),
    /// The store refused to cancel job `#id` — not this agent's own pending
    /// self-booked job (someone else's, the owner's, already fired, gone).
    CancelRefused {
        /// The job number asked for.
        id: u32,
        /// Why, in Chinese, for the agent.
        why: String,
    },
}

pub fn describe_rejects(rejects: &[ScheduleReject]) -> String {
    if rejects.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "⚠️ 你的 [KAGE_SCHEDULE]／[KAGE_UNSCHEDULE] 沒有全部成立，這些沒有排進去（或沒有取消）：\n",
    );
    for r in rejects {
        s.push_str(&format!("・{}\n", r.explain()));
    }
    s.push_str(
        "\n請自己判斷怎麼處理：改寫成別的時間、把幾件事合併成一個提醒、\
         先清掉已經沒用的待辦，或直接告訴 owner 這個上限該不該調。\
         不要當作它已經排好了。",
    );
    s
}

impl ScheduleReject {
    /// One line, in Chinese, for the agent to read on its next turn.
    pub fn explain(&self) -> String {
        match self {
            Self::BadTime(raw) => format!(
                "看不懂時間 {raw:?}。用 `in=15m`／`in=2h`／`in=1d`，或 `at=2026-08-02T08:30`（台北時間）。"
            ),
            Self::NoInstruction => {
                "少了 `do=`（要思考的後續）或 `say=`（到時只貼這行字、不叫醒你的純文字提醒）。\
                 do= 要寫清楚未來的你該做什麼——那時候你不會記得現在的脈絡。"
                    .to_string()
            }
            Self::TooMany => format!(
                "已經有 {MAX_PENDING_PER_AGENT} 個排定的後續任務在等，先讓它們跑完。"
            ),
            Self::UnknownEvent { code, why } => format!(
                "`for={code}` 綁不到行程：{why}。確認行事曆清單上的代號再排一次；不需要綁就拿掉 for=。"
            ),
            Self::BadTier(raw) => format!(
                "看不懂 `tier={raw}`。只收 `tier=輕`／`tier=中`／`tier=重`（或 light／normal／heavy）；不確定就拿掉 tier=，照平常跑。"
            ),
            Self::BadModel(raw) => format!(
                "看不懂 `model={raw}`。自己排的任務只收 `model=same`（跟對話同一個模型）；要輕一點或重一點用 `tier=`，要固定用某個模型就請對方用 `/job` 設成定期任務。"
            ),
            Self::BadLimit(why) => format!(
                "`limit=` 沒有成立：{why}。寫法：{}。",
                crate::bot::job_limit::how_to_write()
            ),
            Self::BadPick(why) => format!(
                "`pick=` 沒有成立：{why}。寫法：`[KAGE_SCHEDULE: in=3d, pick=收到了|還沒|不追了, say=退款收到了嗎？]`。"
            ),
            Self::BadWait(why) => format!(
                "`wait=` 沒有成立：{why}。寫法：`[KAGE_SCHEDULE: in=10m, wait=file:/絕對路徑, wait=idle:<agent>, wait=job:#12, do=…]`，wait= 要放在 do=／say= 前面，可以寫好幾個（全部成立才開回合）。"
            ),
            Self::BadCancel(raw) => format!(
                "看不懂要取消哪一個 {raw:?}。寫 `[KAGE_UNSCHEDULE: id=464]`，號碼看回合開頭「你自己排的待觸發排程」那行。"
            ),
            Self::CancelRefused { id, why } => format!("沒有取消 #{id}：{why}"),
        }
    }
}

/// Strip `[KAGE_SCHEDULE: …]` lines out of a reply, returning the cleaned text
/// plus what was asked for.
///
/// Mirrors [`crate::bot::cross_agent::extract_ask_markers`]: a marker owns its
/// whole line, anything unparseable passes through as ordinary text (so a reply
/// that merely *mentions* the marker is not silently eaten), and trailing blank
/// lines are trimmed.
pub fn extract_schedule_markers(
    text: &str,
    now: DateTime<Utc>,
    already_pending: usize,
) -> (String, Vec<SelfScheduleRequest>, Vec<ScheduleReject>) {
    let mut cleaned: Vec<&str> = Vec::new();
    let mut ok: Vec<SelfScheduleRequest> = Vec::new();
    let mut rejects: Vec<ScheduleReject> = Vec::new();
    let mut cancels: Vec<SelfScheduleRequest> = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with(UNSCHEDULE_PREFIX) && trimmed.ends_with(']') {
            match parse_unschedule_line(trimmed) {
                Some(id) => cancels.push(SelfScheduleRequest::cancel_of(id, now)),
                None => rejects.push(ScheduleReject::BadCancel(trimmed.to_string())),
            }
            continue;
        }
        if !trimmed.starts_with("[KAGE_SCHEDULE:") || !trimmed.ends_with(']') {
            cleaned.push(line);
            continue;
        }
        // From here the line IS a marker attempt: consume it either way, so a
        // malformed one does not leak the raw syntax into the user's chat.
        match parse_schedule_line(trimmed, now) {
            Ok(req) => {
                if already_pending + ok.len() >= MAX_PENDING_PER_AGENT {
                    rejects.push(ScheduleReject::TooMany);
                } else {
                    ok.push(req);
                }
            }
            Err(e) => rejects.push(e),
        }
    }

    while cleaned.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        cleaned.pop();
    }
    // Cancellations first: a reply that drops a wrong booking and books the
    // right one must not have the new one refused for the slot the old one
    // was about to free.
    cancels.extend(ok);
    (cleaned.join("\n"), cancels, rejects)
}

/// `[KAGE_UNSCHEDULE: id=464]` — also `id=#464`, `#464`, `464`.
pub const UNSCHEDULE_PREFIX: &str = "[KAGE_UNSCHEDULE:";

fn parse_unschedule_line(trimmed: &str) -> Option<u32> {
    let inner = trimmed
        .strip_prefix(UNSCHEDULE_PREFIX)?
        .strip_suffix(']')?
        .trim();
    let inner = inner.strip_prefix("id=").unwrap_or(inner).trim();
    inner.trim_start_matches('#').trim().parse().ok()
}

/// Resolve each request's `for=#code` with `resolve` (kage's calendar copy in
/// production). A code that does not resolve rejects the request — booking it
/// untied would quietly lose the one thing it was asked for, and the agent
/// is told why. Pure, so it is testable without a calendar.
pub fn resolve_links(
    requests: Vec<SelfScheduleRequest>,
    resolve: impl Fn(&str) -> Result<crate::calendar::EventLink, String>,
) -> (Vec<SelfScheduleRequest>, Vec<ScheduleReject>) {
    let mut ok = Vec::new();
    let mut rejects = Vec::new();
    for mut r in requests {
        match r.link_code.clone() {
            None => ok.push(r),
            Some(code) => match resolve(&code) {
                Ok(link) => {
                    r.linked = Some(link);
                    ok.push(r);
                }
                Err(why) => rejects.push(ScheduleReject::UnknownEvent { code: format!("#{code}"), why }),
            },
        }
    }
    (ok, rejects)
}

fn parse_schedule_line(
    trimmed: &str,
    now: DateTime<Utc>,
) -> Result<SelfScheduleRequest, ScheduleReject> {
    let inner = trimmed
        .strip_prefix("[KAGE_SCHEDULE:")
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or("")
        .trim();

    // `do=` wakes the agent with an instruction; `say=` posts fixed text with
    // no model turn. Whichever keyword comes first owns the rest of the line
    // verbatim — so the text may contain commas, and even the other keyword
    // (`say=todo=…`). Split on the keyword, never on commas.
    // Only where a field starts counts, so a `wait=file:/tmp/do=x` path is
    // not mistaken for the instruction. A space starts a field too
    // (`in=2h do=…`), except inside a `wait=` or `pick=` value, whose text
    // may itself hold a space (`wait=file:/tmp/build do=ready`).
    let keys = [("do=", false), ("say=", true)];
    let at_field_start = |pos: usize| {
        let before = &inner[..pos];
        match before.chars().last() {
            None | Some(',') => true,
            Some(c) if c.is_whitespace() => {
                let field = before.rsplit(',').next().unwrap_or("").trim_start();
                !(field.starts_with("wait=") || field.starts_with("pick="))
            }
            Some(_) => false,
        }
    };
    let (key, pos, notify_only) = keys
        .iter()
        .filter_map(|(key, notify)| {
            inner
                .match_indices(key)
                .map(|(pos, _)| pos)
                .find(|pos| at_field_start(*pos))
                .map(|pos| (*key, pos, *notify))
        })
        .min_by_key(|(_, pos, _)| *pos)
        .ok_or(ScheduleReject::NoInstruction)?;
    let head = inner[..pos].trim().trim_end_matches(',').trim();
    let written = inner[pos + key.len()..].trim();
    let instruction = written.trim_matches('"').trim();
    if instruction.is_empty() {
        return Err(ScheduleReject::NoInstruction);
    }
    if wait_after_instruction(instruction) {
        return Err(ScheduleReject::BadWait(
            "wait= 要放在 do=／say= 前面（do=／say= 後面整段都會被當成內容）".to_string(),
        ));
    }
    // Only for `do=`: a `say=` text is posted as it stands and has no turn to
    // time, so a `limit=` in it can only be part of the text.
    if !notify_only && limit_after_instruction(written) {
        return Err(ScheduleReject::BadLimit(
            "limit= 要放在 do= 前面（do= 後面整段都會被當成內容；內容裡真的要寫這種時間就放進引號）".to_string(),
        ));
    }
    let (head, pick_raw) = take_pick(head);
    let picks = match pick_raw {
        None if notify_only && pick_after_say(instruction) => {
            return Err(ScheduleReject::BadPick("pick= 要放在 say= 前面（say= 後面整段都會原樣貼出）".to_string()));
        }
        None => Vec::new(),
        Some(_) if !notify_only => {
            return Err(ScheduleReject::BadPick(
                "pick= 只能配 say=（按鈕是給人按的，do= 叫醒的是你自己）；選項文字裡也不能出現 do=／say=（它們後面整段會被當成內容）".to_string(),
            ));
        }
        Some(raw) => crate::cron::ack::validate_picks(&raw).map_err(ScheduleReject::BadPick)?,
    };
    let mut link_code = None;
    let mut tier = None;
    let mut same_model = false;
    let mut limit_minutes = None;
    let mut wait = Vec::new();
    let mut time_part = String::new();
    for piece in head.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        if let Some(raw) = piece.strip_prefix("wait=") {
            wait.push(crate::cron::ready::WaitCond::parse(raw).map_err(ScheduleReject::BadWait)?);
            continue;
        }
        if let Some(raw) = piece.strip_prefix("tier=") {
            tier = Some(
                crate::bot::job_tier::JobTier::parse(raw)
                    .ok_or_else(|| ScheduleReject::BadTier(raw.trim().to_string()))?,
            );
            continue;
        }
        if let Some(raw) = piece.strip_prefix("model=") {
            if !crate::bot::job_tier::is_same(raw) {
                return Err(ScheduleReject::BadModel(raw.trim().to_string()));
            }
            same_model = true;
            continue;
        }
        if let Some(raw) = piece.strip_prefix("limit=") {
            if notify_only {
                return Err(ScheduleReject::BadLimit(
                    "limit= 只能配 do=（say= 只貼文字，沒有回合要計時）".to_string(),
                ));
            }
            limit_minutes = Some(crate::bot::job_limit::parse(raw).map_err(ScheduleReject::BadLimit)?);
            continue;
        }
        match piece.strip_prefix("for=") {
            Some(code) => link_code = Some(code.trim().trim_start_matches('#').trim().to_ascii_lowercase()),
            None => {
                if !time_part.is_empty() {
                    time_part.push_str(", ");
                }
                time_part.push_str(piece);
            }
        }
    }

    let at = parse_when(&time_part, now).ok_or_else(|| ScheduleReject::BadTime(time_part.clone()))?;
    Ok(SelfScheduleRequest {
        at: clamp(at, now),
        instruction: instruction.to_string(),
        notify_only,
        link_code,
        linked: None,
        cancel: None,
        picks,
        // A `say=` posts text and wakes no model, so neither would mean anything.
        tier: if notify_only { None } else { tier },
        same_model: same_model && !notify_only,
        limit_minutes,
        wait,
    })
}

/// The fields that may sit before `do=`／`say=`. `pick=`'s value ends where
/// the next one of these starts.
const HEAD_KEYS: [&str; 8] = ["in=", "at=", "for=", "tier=", "model=", "limit=", "pick=", "wait="];

/// Split `pick=…` out of the part before `do=`／`say=`: `(the rest, the raw
/// value)`. The value runs to the next field or the end, so a comma typed
/// inside the options stays in the value and is refused there with a reason,
/// instead of leaking into the time and coming back as "看不懂時間".
fn take_pick(head: &str) -> (String, Option<String>) {
    let at_field_start = |pos: usize| head[..pos].trim_end().chars().last().map_or(true, |c| c == ',');
    let Some(start) = head.match_indices("pick=").map(|(pos, _)| pos).find(|pos| at_field_start(*pos)) else {
        return (head.to_string(), None);
    };
    let value_from = start + "pick=".len();
    let value = &head[value_from..];
    let end = value
        .match_indices(',')
        .map(|(pos, _)| pos)
        .find(|pos| HEAD_KEYS.iter().any(|key| value[pos + 1..].trim_start().starts_with(key)))
        .unwrap_or(value.len());
    let rest = format!("{}{}", &head[..start], &value[end..]);
    (rest, Some(value[..end].trim().to_string()))
}

/// Does a `say=` text end in what was meant as a `pick=` field
/// (`say=好了嗎？, pick=有|沒有`)? Only the `, pick=` shape with `|` options
/// counts, so a reminder that merely mentions the word is left alone.
fn pick_after_say(text: &str) -> bool {
    text.match_indices("pick=").any(|(pos, _)| {
        text[..pos].trim_end().ends_with(',') && text[pos..].contains('|')
    })
}

/// Does the `do=`／`say=` text end in what was meant as a `wait=` field
/// (`do=重跑, wait=file:/x`)? Any `wait=` right after a comma counts — with a
/// misspelt kind (`flie:`) or none at all (`wait=soon`) — and an instruction
/// that merely mentions the word (`把 wait= 的寫法…`) is left alone. Refused
/// rather than kept: the condition would silently become part of the
/// instruction and the turn would open without waiting.
fn wait_after_instruction(text: &str) -> bool {
    text.match_indices("wait=").any(|(pos, _)| text[..pos].trim_end().ends_with(','))
}

/// The same for a `limit=` after `do=`: the turn would open with another limit
/// than was asked for. Any length of time counts, also one kage would not give
/// (`limit=3d`). What an instruction is about does not: a number
/// (`用 offset=0, limit=50 抓下一頁`), or anything inside quotes or brackets.
/// `written` is the instruction with its quotes still on.
fn limit_after_instruction(written: &str) -> bool {
    written.match_indices("limit=").any(|(pos, field)| {
        let before = &written[..pos];
        let within = |open: char, close: char| {
            let (opened, closed) = (before.matches(open).count(), before.matches(close).count());
            if open == close { opened % 2 == 1 } else { opened > closed }
        };
        let pairs = [
            ('"', '"'), ('`', '`'), ('“', '”'), ('「', '」'), ('『', '』'),
            ('(', ')'), ('[', ']'), ('{', '}'), ('（', '）'), ('【', '】'),
        ];
        let enclosed = pairs.into_iter().any(|(open, close)| within(open, close));
        before.trim_end().ends_with(',')
            && !enclosed
            && crate::bot::job_limit::reads_as_time(&written[pos + field.len()..])
    })
}

/// `in=15m` / `in=2h` / `in=1d`, or `at=<once_at syntax>`.
fn parse_when(part: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let part = part.trim();
    if let Some(rel) = part.strip_prefix("in=") {
        let rel = rel.trim();
        let (num, unit) = rel.split_at(rel.find(|c: char| !c.is_ascii_digit())?);
        let n: i64 = num.parse().ok()?;
        let d = match unit.trim() {
            "m" | "min" | "mins" => ChronoDuration::minutes(n),
            "h" | "hr" | "hrs" => ChronoDuration::hours(n),
            "d" | "day" | "days" => ChronoDuration::days(n),
            _ => return None,
        };
        return Some(now + d);
    }
    if let Some(abs) = part.strip_prefix("at=") {
        // Reuse the cron parser so `at=` means exactly what `once_at` means in
        // schedule.yaml — including that a bare `YYYY-MM-DDTHH:MM` is Taipei
        // local time, which is the only form an agent is likely to write.
        return crate::cron::parse_once_at(abs.trim().trim_matches('"')).ok();
    }
    None
}

/// Push `at` forward to at least [`MIN_DELAY`] from `now`. No upper bound.
///
/// The floor still clamps rather than rejects, and for a different reason than
/// the old ceiling did: "in 30 seconds" is a request kage genuinely cannot
/// honour (a turn takes longer than that), so the nearest honourable time is
/// the right answer. A far-future time, by contrast, is perfectly honourable —
/// there is nothing to correct.
fn clamp(at: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    let min = now + MIN_DELAY;
    at.max(min)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> DateTime<Utc> {
        "2026-08-01T02:00:00Z".parse().unwrap()
    }

    #[test]
    fn relative_delay_is_parsed_and_the_marker_leaves_the_reply() {
        let (cleaned, ok, rej) = extract_schedule_markers(
            "第二棒還在跑，我排了後續。\n[KAGE_SCHEDULE: in=15m, do=重跑第二棒並傳報告]",
            t0(),
            0,
        );
        assert_eq!(cleaned, "第二棒還在跑，我排了後續。");
        assert!(rej.is_empty());
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].at, t0() + ChronoDuration::minutes(15));
        assert_eq!(ok[0].instruction, "重跑第二棒並傳報告");
    }


    #[test]
    fn say_books_a_plain_text_reminder_without_a_model_turn() {
        let (cleaned, ok, rej) = extract_schedule_markers(
            "記好了。\n[KAGE_SCHEDULE: at=2026-11-03T09:00, say=10:30 會議，光點路會場]",
            t0(),
            0,
        );
        assert_eq!(cleaned, "記好了。");
        assert!(rej.is_empty());
        assert_eq!(ok.len(), 1);
        assert!(ok[0].notify_only, "say= must book a notify-only job");
        assert_eq!(ok[0].instruction, "10:30 會議，光點路會場", "the text is posted verbatim, commas included");
        assert_eq!(ok[0].at, crate::cron::parse_once_at("2026-11-03T09:00").unwrap());
    }

    #[test]
    fn do_still_wakes_the_agent() {
        let (_, ok, _) = extract_schedule_markers("[KAGE_SCHEDULE: in=2h, do=重查]", t0(), 0);
        assert_eq!(ok.len(), 1);
        assert!(!ok[0].notify_only);
    }

    #[test]
    fn whichever_keyword_comes_first_owns_the_rest_of_the_line() {
        // The text after say= is verbatim — even if it happens to contain
        // "do=" (todo=…). No second parse, no surprise split.
        let (_, ok, rej) = extract_schedule_markers(
            "[KAGE_SCHEDULE: in=1d, say=todo=買牛奶, do=不要理這段]",
            t0(),
            0,
        );
        assert!(rej.is_empty());
        assert!(ok[0].notify_only);
        assert_eq!(ok[0].instruction, "todo=買牛奶, do=不要理這段");
    }

    #[test]
    fn an_empty_say_is_refused_like_an_empty_do() {
        let (_, ok, rej) = extract_schedule_markers("[KAGE_SCHEDULE: in=1h, say=]", t0(), 0);
        assert!(ok.is_empty());
        assert_eq!(rej, vec![ScheduleReject::NoInstruction]);
        assert!(
            ScheduleReject::NoInstruction.explain().contains("say="),
            "the correction must mention the plain-text form too, or the agent keeps guessing"
        );
    }

    #[test]
    fn the_instruction_may_contain_commas() {
        // 拆在第一個 `do=`，不是拆在逗號——指示本身幾乎一定有逗號。
        let (_, ok, _) = extract_schedule_markers(
            "[KAGE_SCHEDULE: in=2h, do=先確認結果，再決定要不要改結論，然後傳給 Owner]",
            t0(),
            0,
        );
        assert_eq!(ok[0].instruction, "先確認結果，再決定要不要改結論，然後傳給 Owner");
    }

    #[test]
    fn absolute_time_uses_the_same_meaning_as_schedule_yaml() {
        // `at=` 直接沿用 cron 的 once_at 解析：裸寫的時間是台北時間。
        // 這樣 agent 不需要學第二套時間語法，也不會把 UTC 當本地時間。
        let (_, ok, rej) =
            extract_schedule_markers("[KAGE_SCHEDULE: at=2026-08-01T18:00, do=x]", t0(), 0);
        assert!(rej.is_empty(), "{rej:?}");
        // 台北 18:00 = UTC 10:00
        assert_eq!(ok[0].at.to_rfc3339(), "2026-08-01T10:00:00+00:00");
    }

    #[test]
    fn a_delay_that_is_too_short_is_pulled_up_not_dropped() {
        // 1 分鐘後的「後續」其實是同一輪被拆成兩半，會白白多開一個 session。
        // 但直接丟掉會讓 agent 以為自己排好了——夾到下限，意圖保留。
        let (_, ok, _) = extract_schedule_markers("[KAGE_SCHEDULE: in=1m, do=x]", t0(), 0);
        assert_eq!(ok[0].at, t0() + MIN_DELAY);
    }



    #[test]
    fn the_pending_cap_is_pinned_to_the_requested_number() {
        // 這裡刻意釘死數值，不是用符號比較。上面那些測試都拿常數去算，所以
        // 把 50 偷偷改小它們全部照樣綠。值本身就是需求時，測試就該擋住值被改掉。
        assert_eq!(MAX_PENDING_PER_AGENT, 50);
    }
    #[test]
    fn rejects_produce_a_note_that_tells_the_agent_to_deal_with_it() {
        let note = describe_rejects(&[ScheduleReject::TooMany]);
        assert!(!note.is_empty());
        assert!(note.contains("沒有排進去"), "必須明說它沒成立: {note}");
        assert!(
            note.contains("不要當作它已經排好了"),
            "最危險的失敗是 agent 以為排好了: {note}"
        );
        assert!(
            note.contains("告訴 owner"),
            "應保留回報調整的選項: {note}"
        );
    }

    #[test]
    fn no_rejects_produces_no_note() {
        // 正常那一輪不該多出任何字。
        assert!(describe_rejects(&[]).is_empty());
    }

    /// Guard for the **call site**. `ScheduleReject` 的註解本來就寫著
    /// 「surfaced to the agent so it can correct itself」——但實際上只有一行
    /// `tracing::warn!`，agent 和使用者都看不到。註解是願望，不是事實。
    #[test]
    fn the_pipeline_surfaces_rejects_and_does_not_only_log_them() {
        let src = include_str!("pipeline.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            body.contains("self_schedule::describe_rejects("),
            "被拒絕的排程必須做成給人看的文字"
        );
        assert!(
            body.contains("warnings.push(schedule_reject_note)"),
            "那段文字必須真的掛到回覆旁邊——只算出來不送出去等於沒做"
        );
    }
    #[test]
    fn a_far_future_booking_is_kept_exactly() {
        let (_, ok, rej) = extract_schedule_markers("[KAGE_SCHEDULE: in=730d, do=renew]", t0(), 0);
        assert_eq!(ok.len(), 1, "遠期預約不該被拒絕");
        assert_eq!(
            ok[0].at,
            t0() + ChronoDuration::days(730),
            "遠期時間必須原封不動——夾它等於在錯的時間叫醒 agent"
        );
        assert!(rej.is_empty());
    }

    #[test]
    fn a_delay_that_is_too_short_is_still_pushed_to_the_floor() {
        // 下限保留：一輪對話本身就不只一分鐘，「馬上」是 kage 真的做不到的請求。
        let (_, ok, _) = extract_schedule_markers("[KAGE_SCHEDULE: in=2m, do=x]", t0(), 0);
        assert_eq!(ok[0].at, t0() + MIN_DELAY);
    }

    #[test]
    fn an_agent_cannot_queue_unbounded_work_for_itself() {
        // 會自己排工作的 agent 可以永遠排下去。這是燒錢，而且會在半夜以 TG
        // 訊息的形式抵達。
        let attempts = MAX_PENDING_PER_AGENT + 2;
        let body = (0..attempts)
            .map(|i| format!("[KAGE_SCHEDULE: in=1h, do=job{i}]"))
            .collect::<Vec<_>>()
            .join("\n");
        let (_, ok, rej) = extract_schedule_markers(&body, t0(), 0);
        assert_eq!(ok.len(), MAX_PENDING_PER_AGENT);
        assert_eq!(rej.len(), attempts - MAX_PENDING_PER_AGENT);
        assert!(rej.iter().all(|r| *r == ScheduleReject::TooMany));
    }

    #[test]
    fn existing_pending_jobs_count_towards_the_cap() {
        let (_, ok, rej) =
            extract_schedule_markers("[KAGE_SCHEDULE: in=1h, do=x]", t0(), MAX_PENDING_PER_AGENT);
        assert!(ok.is_empty());
        assert_eq!(rej, vec![ScheduleReject::TooMany]);
    }

    #[test]
    fn a_job_with_no_instruction_is_refused() {
        // 沒有指示的排程會在未來叫醒 agent，讓它花一整輪發現自己不知道要幹嘛。
        for line in [
            "[KAGE_SCHEDULE: in=1h]",
            "[KAGE_SCHEDULE: in=1h, do=]",
            "[KAGE_SCHEDULE: in=1h, do=\"\"]",
        ] {
            let (_, ok, rej) = extract_schedule_markers(line, t0(), 0);
            assert!(ok.is_empty(), "{line}");
            assert_eq!(rej, vec![ScheduleReject::NoInstruction], "{line}");
        }
    }

    #[test]
    fn an_unparseable_time_is_reported_back_not_swallowed() {
        let (cleaned, ok, rej) =
            extract_schedule_markers("[KAGE_SCHEDULE: in=下週, do=x]", t0(), 0);
        assert!(ok.is_empty());
        assert!(matches!(rej[0], ScheduleReject::BadTime(_)));
        // 壞掉的標記仍然要從回覆裡拿掉——使用者不該看到我們的內部語法。
        assert_eq!(cleaned, "");
        assert!(rej[0].explain().contains("in=15m"), "錯誤訊息要給出正確用法");
    }

    #[test]
    fn a_line_that_merely_mentions_the_marker_passes_through() {
        // 討論這個功能本身的回覆不可以被吃掉。
        let text = "你可以用 [KAGE_SCHEDULE: in=15m, do=…] 這種寫法排後續。";
        let (cleaned, ok, rej) = extract_schedule_markers(text, t0(), 0);
        assert_eq!(cleaned, text, "行首不是標記就原樣保留");
        assert!(ok.is_empty() && rej.is_empty());
    }

    #[test]
    fn a_tier_is_read_in_chinese_and_english_and_leaves_the_reply() {
        let (cleaned, ok, rej) = extract_schedule_markers(
            "好。\n[KAGE_SCHEDULE: in=2h, tier=重, do=寫週報]\n[KAGE_SCHEDULE: tier=light, in=1h, do=看檔案有沒有變]",
            t0(),
            0,
        );
        assert_eq!(cleaned, "好。");
        assert!(rej.is_empty(), "{rej:?}");
        assert_eq!(ok[0].tier, Some(crate::bot::job_tier::JobTier::Heavy));
        assert_eq!(ok[0].at, t0() + ChronoDuration::hours(2));
        assert_eq!(ok[1].tier, Some(crate::bot::job_tier::JobTier::Light));
        assert_eq!(ok[1].at, t0() + ChronoDuration::hours(1));
    }

    #[test]
    fn no_tier_means_as_today_and_tier_inside_the_instruction_is_just_text() {
        let (_, ok, rej) =
            extract_schedule_markers("[KAGE_SCHEDULE: in=1h, do=把 tier=重 寫進文件]", t0(), 0);
        assert!(rej.is_empty());
        assert_eq!(ok[0].tier, None);
        assert_eq!(ok[0].instruction, "把 tier=重 寫進文件");
    }

    #[test]
    fn an_unknown_tier_is_refused_not_dropped() {
        let (cleaned, ok, rej) =
            extract_schedule_markers("[KAGE_SCHEDULE: in=1h, tier=超重, do=x]", t0(), 0);
        assert!(ok.is_empty());
        assert_eq!(cleaned, "");
        assert_eq!(rej, vec![ScheduleReject::BadTier("超重".into())]);
        assert!(rej[0].explain().contains("tier=輕"));
    }

    #[test]
    fn the_same_model_can_be_asked_for_beside_a_tier_or_alone() {
        let book = |line: &str| {
            let (cleaned, mut ok, rej) = extract_schedule_markers(line, t0(), 0);
            assert!(cleaned.is_empty() && rej.is_empty(), "{line}: {rej:?}");
            ok.remove(0)
        };
        let both = book("[KAGE_SCHEDULE: in=2h, tier=輕, model=same, do=看一下]");
        assert!(both.same_model);
        assert_eq!(both.tier, Some(crate::bot::job_tier::JobTier::Light));
        assert_eq!((both.at, both.instruction.as_str()), (t0() + ChronoDuration::hours(2), "看一下"));
        assert!(book("[KAGE_SCHEDULE: model=跟對話一樣, in=2h, do=看一下]").same_model);
        let inside = book("[KAGE_SCHEDULE: in=2h, tier=輕, do=把 model=same 寫進文件]");
        assert!(!inside.same_model);
        assert_eq!(inside.instruction, "把 model=same 寫進文件");
        // Text posted as it stands wakes no model.
        assert!(!book("[KAGE_SCHEDULE: in=2h, model=same, say=繳費]").same_model);
        // The options of a question end where this field starts.
        let asked = book("[KAGE_SCHEDULE: in=2h, pick=有|沒有, model=same, say=到了嗎]");
        assert_eq!(asked.picks, ["有", "沒有"]);
    }

    #[test]
    fn another_model_in_a_booking_is_refused_with_what_to_do_instead() {
        let (cleaned, ok, rej) = extract_schedule_markers("[KAGE_SCHEDULE: in=1h, model=opus, do=x]", t0(), 0);
        assert!(cleaned.is_empty() && ok.is_empty());
        assert_eq!(rej, vec![ScheduleReject::BadModel("opus".into())]);
        let why = rej[0].explain();
        assert!(why.contains("model=opus") && why.contains("`model=same`") && why.contains("`/job`"), "{why}");
    }

    #[test]
    fn a_limit_is_read_and_leaves_the_reply() {
        let (cleaned, ok, rej) = extract_schedule_markers(
            "好。\n[KAGE_SCHEDULE: in=5m, tier=重, limit=3h, do=接著做]\n[KAGE_SCHEDULE: limit=1h30m, in=1h, do=看一下]\n[KAGE_SCHEDULE: in=2h, do=重查]",
            t0(),
            0,
        );
        assert_eq!(cleaned, "好。");
        assert!(rej.is_empty(), "{rej:?}");
        assert_eq!(ok.iter().map(|r| r.limit_minutes).collect::<Vec<_>>(), [Some(180), Some(90), None]);
        assert_eq!(ok[0].at, t0() + ChronoDuration::minutes(5), "limit= 不算進時間");
        assert_eq!(ok[0].tier, Some(crate::bot::job_tier::JobTier::Heavy));
        assert_eq!(ok[0].instruction, "接著做");
        assert_eq!(ok[1].at, t0() + ChronoDuration::hours(1));
    }

    /// An agent that asked for three days and quietly got twelve hours would
    /// plan its work around a time it does not have.
    #[test]
    fn a_limit_kage_cannot_give_is_refused_not_rounded() {
        for marker in [
            "[KAGE_SCHEDULE: in=5m, limit=3d, do=x]",
            "[KAGE_SCHEDULE: in=5m, limit=5m, do=x]",
            "[KAGE_SCHEDULE: in=5m, limit=13h, do=x]",
            "[KAGE_SCHEDULE: in=5m, limit=, do=x]",
            "[KAGE_SCHEDULE: in=5m, limit=三小時, do=x]",
        ] {
            let err = one(marker).unwrap_err();
            assert!(matches!(err, ScheduleReject::BadLimit(_)), "{marker} → {err:?}");
            let note = describe_rejects(&[err]);
            assert!(note.contains("limit=3h") && note.contains("10 分鐘到 12 小時") && note.contains("不寫就是 1 小時"), "{note}");
        }
    }

    #[test]
    fn a_limit_only_goes_with_do() {
        let err = one("[KAGE_SCHEDULE: in=5m, limit=3h, say=繳費]").unwrap_err();
        assert!(matches!(&err, ScheduleReject::BadLimit(why) if why.contains("do=")), "{err:?}");
        // With options in front of it too: pick= ends where limit= starts.
        let err = one("[KAGE_SCHEDULE: in=5m, pick=好了|還沒, limit=3h, say=好了嗎？]").unwrap_err();
        assert!(matches!(err, ScheduleReject::BadLimit(_)), "{err:?}");
    }

    /// Whatever it says, one kage could read or one it could not. The note
    /// tells how to write it, and how to write about one.
    #[test]
    fn a_limit_written_after_do_is_refused_not_swallowed_into_the_instruction() {
        for text in [
            "重跑測試, limit=3h",
            "重跑測試, limit=3d",
            "重跑測試, limit=90 minutes",
            "重跑測試, limit=3小時",
            "\"重跑測試\", limit=3h",
            "重跑測試（先看 `status`）, limit=3h",
        ] {
            let err = one(&format!("[KAGE_SCHEDULE: in=5m, do={text}]")).unwrap_err();
            let note = describe_rejects(&[err.clone()]);
            assert!(matches!(err, ScheduleReject::BadLimit(_)), "{text}: {err:?}");
            assert!(note.contains("放在 do= 前面") && note.contains("放進引號"), "{note}");
        }
    }

    /// The word is ordinary text, and so is a parameter: a number, or anything
    /// in quotes or brackets.
    #[test]
    fn an_instruction_may_talk_about_a_limit() {
        for text in [
            "把 limit=3h 寫進文件",
            "用 page=1 limit=50 重抓",
            "先重跑，limit=3h 那份也看",
            "用 API 參數 offset=0, limit=50 抓下一頁",
            "重抓 page=1, limit=50",
            "查「timeout=30m, limit=3h」的結果",
            "查設定（timeout=30m, limit=3h）再整理",
            "把 [timeout=30m, limit=3h] 寫進文件",
            "跑 `job timeout=30m, limit=3h` 再回報",
            "查 \"timeout=30m, limit=3h\" 的結果",
            "\"把 timeout=30m, limit=3h 寫進文件\"",
        ] {
            let req = one(&format!("[KAGE_SCHEDULE: in=5m, do={text}]")).unwrap_or_else(|e| panic!("{text}: {e:?}"));
            assert_eq!((req.instruction.as_str(), req.limit_minutes), (text.trim_matches('"'), None));
        }
        // Quoted text and a limit of its own, where a limit belongs.
        let req = one("[KAGE_SCHEDULE: in=5m, limit=2h, do=\"把 limit=3h, limit=4h 寫進文件\"]").unwrap();
        assert_eq!((req.instruction.as_str(), req.limit_minutes), ("把 limit=3h, limit=4h 寫進文件", Some(120)));
    }

    /// A reminder's text goes out as it was written, commas and settings in it.
    #[test]
    fn a_reminder_may_talk_about_a_limit() {
        let req = one("[KAGE_SCHEDULE: in=5m, say=核對設定 timeout=30m, limit=3h]").unwrap();
        assert!(req.notify_only);
        assert_eq!((req.instruction.as_str(), req.limit_minutes), ("核對設定 timeout=30m, limit=3h", None));
    }

    #[test]
    fn a_say_reminder_carries_no_tier() {
        let (_, ok, _) = extract_schedule_markers("[KAGE_SCHEDULE: in=1h, tier=重, say=繳費]", t0(), 0);
        assert!(ok[0].notify_only);
        assert_eq!(ok[0].tier, None);
    }

    #[test]
    fn a_reminder_can_be_tied_to_an_event_and_an_unknown_code_is_refused() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-11T15:00:00Z").unwrap().with_timezone(&Utc);
        let text = "好\n[KAGE_SCHEDULE: at=2026-12-14T09:00, for=#K3F9Q, say=會員優惠要先登錄，帶證件]\n[KAGE_SCHEDULE: in=2h, say=喝水]";
        let (_, reqs, rejects) = extract_schedule_markers(text, now, 0);
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(reqs[0].link_code.as_deref(), Some("k3f9q"));
        assert_eq!(reqs[0].instruction, "會員優惠要先登錄，帶證件", "commas stay in the text");
        assert_eq!(reqs[1].link_code, None);
        let link = crate::calendar::EventLink {
            calendar: "家族".into(),
            event_id: "g1".into(),
            start: "2026-12-16T15:00:00+08:00".into(),
            end: "2026-12-18T11:00:00+08:00".into(),
            all_day: false,
            summary: "住宿".into(),
        };
        let found = link.clone();
        let (ok, rejects) = resolve_links(reqs.clone(), move |code| {
            if code == "k3f9q" { Ok(found.clone()) } else { Err("找不到".into()) }
        });
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0].linked.as_ref(), Some(&link));
        assert!(rejects.is_empty());
        let (ok, rejects) = resolve_links(reqs, |_| Err("找不到 #k3f9q".into()));
        assert_eq!(ok.len(), 1, "the untied one still books");
        assert_eq!(rejects.len(), 1);
        assert!(rejects[0].explain().contains("綁不到行程：找不到 #k3f9q"), "{}", rejects[0].explain());
    }


    #[test]
    fn unschedule_is_read_in_every_spelling_and_leaves_the_reply() {
        let (cleaned, ok, rej) = extract_schedule_markers(
            "排錯了，收回。\n[KAGE_UNSCHEDULE: id=464]\n[KAGE_UNSCHEDULE: #12]\n[KAGE_UNSCHEDULE: id=#7]",
            t0(),
            0,
        );
        assert_eq!(cleaned, "排錯了，收回。");
        assert!(rej.is_empty(), "{rej:?}");
        let ids: Vec<Option<u32>> = ok.iter().map(|r| r.cancel).collect();
        assert_eq!(ids, vec![Some(464), Some(12), Some(7)]);
    }

    #[test]
    fn an_unreadable_unschedule_is_reported_not_swallowed() {
        let (cleaned, ok, rej) =
            extract_schedule_markers("好。\n[KAGE_UNSCHEDULE: 夜班那個]", t0(), 0);
        assert_eq!(cleaned, "好。", "the raw syntax must not reach the chat");
        assert!(ok.is_empty());
        assert!(matches!(rej.as_slice(), [ScheduleReject::BadCancel(_)]), "{rej:?}");
    }

    #[test]
    fn cancellations_come_first_and_do_not_use_up_the_cap() {
        // At the cap already: the booking is refused by the store later if
        // the cancel does not free a slot — but the parser itself must not
        // count a cancellation as a booking, and must hand it over first.
        let (_, ok, rej) = extract_schedule_markers(
            "[KAGE_SCHEDULE: in=1h, do=對的那個]\n[KAGE_UNSCHEDULE: id=9]",
            t0(),
            MAX_PENDING_PER_AGENT - 1,
        );
        assert!(rej.is_empty(), "{rej:?}");
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0].cancel, Some(9), "cancel must be applied before the booking");
        assert_eq!(ok[1].cancel, None);
        assert_eq!(ok[1].instruction, "對的那個");
    }

    #[test]
    fn a_booking_is_never_a_cancellation() {
        let (_, ok, _) = extract_schedule_markers("[KAGE_SCHEDULE: in=2h, do=重查]", t0(), 0);
        assert_eq!(ok[0].cancel, None);
    }


    fn one(marker: &str) -> Result<SelfScheduleRequest, ScheduleReject> {
        let (_, mut ok, mut rej) = extract_schedule_markers(marker, t0(), 0);
        match (ok.pop(), rej.pop()) {
            (Some(req), None) => Ok(req),
            (None, Some(r)) => Err(r),
            other => panic!("expected exactly one outcome, got {other:?}"),
        }
    }

    #[test]
    fn pick_books_a_question_with_its_own_options() {
        let req = one("[KAGE_SCHEDULE: in=3d, pick=收到了|還沒|不追了, say=退款收到了嗎？]").unwrap();
        assert!(req.notify_only);
        assert_eq!(req.instruction, "退款收到了嗎？");
        assert_eq!(req.picks, vec!["收到了", "還沒", "不追了"]);
        assert_eq!(req.at, t0() + ChronoDuration::days(3));
    }

    #[test]
    fn pick_may_sit_anywhere_before_say() {
        let req = one("[KAGE_SCHEDULE: pick=有|沒有, at=2026-11-03T09:00, for=#Ab12C, say=掛到號了嗎？]").unwrap();
        assert_eq!(req.picks, vec!["有", "沒有"]);
        assert_eq!(req.link_code.as_deref(), Some("ab12c"));
        assert_eq!(req.at, crate::cron::parse_once_at("2026-11-03T09:00").unwrap());
    }

    #[test]
    fn a_reminder_without_pick_has_no_options() {
        assert!(one("[KAGE_SCHEDULE: in=1d, say=繳費]").unwrap().picks.is_empty());
        assert!(one("[KAGE_SCHEDULE: in=1d, do=重查]").unwrap().picks.is_empty());
    }

    #[test]
    fn pick_only_goes_with_say() {
        let err = one("[KAGE_SCHEDULE: in=1d, pick=有|沒有, do=問他掛號了沒]").unwrap_err();
        assert!(matches!(err, ScheduleReject::BadPick(_)), "{err:?}");
        assert!(err.explain().contains("say="), "the correction must say what it goes with: {}", err.explain());
    }

    #[test]
    fn bad_options_are_refused_with_the_reason() {
        for (marker, word) in [
            ("[KAGE_SCHEDULE: in=1d, pick=只有一個, say=好了嗎？]", "2"),
            ("[KAGE_SCHEDULE: in=1d, pick=一|二|三|四|五, say=好了嗎？]", "4"),
            ("[KAGE_SCHEDULE: in=1d, pick=有|有, say=好了嗎？]", "重複"),
            ("[KAGE_SCHEDULE: in=1d, pick=有,沒有|算了, say=好了嗎？]", "逗號"),
            ("[KAGE_SCHEDULE: in=1d, pick=一二三四五六七八九十一|好, say=好了嗎？]", "10"),
            ("[KAGE_SCHEDULE: in=1d, pick=, say=好了嗎？]", "2"),
        ] {
            let err = one(marker).unwrap_err();
            assert!(matches!(err, ScheduleReject::BadPick(_)), "{marker} → {err:?}");
            assert!(err.explain().contains(word), "{marker} → {}", err.explain());
        }
    }

    #[test]
    fn a_question_with_options_has_no_length_limit() {
        let long = "問".repeat(400);
        let req = one(&format!("[KAGE_SCHEDULE: in=1d, pick=有|沒有, say={long}]")).expect("a long question is still booked");
        assert_eq!(req.instruction, long, "and it is booked whole, not cut");
        assert_eq!(req.picks, vec!["有".to_string(), "沒有".to_string()]);
        assert!(req.notify_only);
    }

    /// `do=`／`say=` only start the instruction where a field starts, so an
    /// option that merely contains one (`pick=todo=完成|略過`) stays whole.
    #[test]
    fn an_option_containing_a_field_keyword_is_kept_whole() {
        let req = one("[KAGE_SCHEDULE: in=1d, pick=todo=完成|略過, say=報告交了嗎？]").unwrap();
        assert_eq!(req.picks, vec!["todo=完成".to_string(), "略過".to_string()]);
        assert_eq!(req.instruction, "報告交了嗎？");
        // The plain mistake keeps its plain reason.
        let err = one("[KAGE_SCHEDULE: in=1d, pick=有|沒有, do=去查]").unwrap_err();
        assert!(err.explain().contains("只能配"), "{}", err.explain());
    }

    /// `say=` owns the rest of the line, so a `pick=` after it would be
    /// posted as text under the default buttons — refuse it instead.
    #[test]
    fn pick_after_say_is_refused_instead_of_posted_as_text() {
        let err = one("[KAGE_SCHEDULE: in=1d, say=退款收到了嗎？, pick=收到了|還沒]").unwrap_err();
        assert!(matches!(err, ScheduleReject::BadPick(_)), "{err:?}");
        assert!(err.explain().contains("前面"), "{}", err.explain());
        // …while a reminder that merely mentions the word is untouched.
        assert!(one("[KAGE_SCHEDULE: in=1d, say=記得 pick=的寫法]").is_ok());
    }

    /// Both halves of the shape are needed before a reminder is refused: a
    /// comma right before `pick=` AND `|` options after it. Either one alone
    /// is ordinary reminder text and must still go out.
    #[test]
    fn a_reminder_with_only_half_the_pick_shape_still_goes_out() {
        // `|` options, but no comma before the word.
        let job = one("[KAGE_SCHEDULE: in=1d, say=設定檔裡 pick=有|沒有 是選項的寫法]").unwrap();
        assert!(job.picks.is_empty(), "{:?}", job.picks);
        // A comma before the word, but nothing that looks like options.
        let job = one("[KAGE_SCHEDULE: in=1d, say=記得帶傘, pick=的寫法之後再看]").unwrap();
        assert!(job.picks.is_empty(), "{:?}", job.picks);
    }

    #[test]
    fn a_refused_question_reaches_the_agent_through_the_usual_note() {
        let note = describe_rejects(&[ScheduleReject::BadPick("選項「有」重複了".to_string())]);
        assert!(note.contains("重複") && note.contains(&format!("{}=收到了", "pick")), "{note}");
    }

    #[test]
    fn a_refused_cancellation_tells_the_agent_which_and_why() {
        let note = describe_rejects(&[ScheduleReject::CancelRefused {
            id: 385,
            why: "這是 owner 排的".into(),
        }]);
        assert!(note.contains("#385") && note.contains("owner 排的"), "{note}");
    }

    // ── wait=：依賴沒好就延五分鐘，由 kage 判斷 ──────────────────────────

    #[test]
    fn wait_conditions_are_read_in_order_and_may_repeat() {
        use crate::cron::ready::WaitCond;
        let req = one("[KAGE_SCHEDULE: in=10m, wait=file:/srv/out/done, wait=idle:writer, wait=job:#12, do=接著做下一段]").unwrap();
        assert_eq!(
            req.wait,
            vec![WaitCond::File("/srv/out/done".into()), WaitCond::Idle("writer".into()), WaitCond::Job(12)]
        );
        assert_eq!(req.instruction, "接著做下一段");
        assert_eq!(req.at, t0() + ChronoDuration::minutes(10), "wait= 不算進時間");
    }

    #[test]
    fn no_wait_means_an_empty_list() {
        assert!(one("[KAGE_SCHEDULE: in=1h, do=重查]").unwrap().wait.is_empty());
    }

    #[test]
    fn wait_works_with_say_and_beside_tier_for_and_pick() {
        use crate::cron::ready::WaitCond;
        let req = one("[KAGE_SCHEDULE: in=1d, pick=好了|還沒, wait=file:/srv/out/done, say=報告好了嗎？]").unwrap();
        assert_eq!(req.wait, vec![WaitCond::File("/srv/out/done".into())]);
        assert_eq!(req.picks, vec!["好了".to_string(), "還沒".to_string()], "pick= 的值停在 wait= 前面");
        let req = one("[KAGE_SCHEDULE: wait=job:#7, tier=重, in=2h, do=寫週報]").unwrap();
        assert_eq!(req.wait, vec![WaitCond::Job(7)]);
        assert!(req.tier.is_some());
    }

    #[test]
    fn do_and_say_inside_a_wait_path_do_not_start_the_instruction() {
        use crate::cron::ready::WaitCond;
        let req = one("[KAGE_SCHEDULE: in=10m, wait=file:/tmp/do=ready, say=好了]").unwrap();
        assert_eq!(req.wait, vec![WaitCond::File("/tmp/do=ready".into())]);
        assert!(req.notify_only);
        assert_eq!(req.instruction, "好了");
        let req = one("[KAGE_SCHEDULE: in=10m, wait=file:/srv/say=x, do=接著做]").unwrap();
        assert_eq!(req.wait, vec![WaitCond::File("/srv/say=x".into())]);
        assert!(!req.notify_only);
    }

    #[test]
    fn a_bad_wait_is_refused_with_its_reason_not_booked_without_it() {
        for (marker, needle) in [
            ("[KAGE_SCHEDULE: in=1h, wait=file:out/done, do=x]", "絕對路徑"),
            ("[KAGE_SCHEDULE: in=1h, wait=idle:, do=x]", "agent"),
            ("[KAGE_SCHEDULE: in=1h, wait=job:#下一棒, do=x]", "排程號"),
            ("[KAGE_SCHEDULE: in=1h, wait=soon, do=x]", "file:"),
        ] {
            match one(marker) {
                Err(ScheduleReject::BadWait(why)) => assert!(why.contains(needle), "{marker}: {why}"),
                other => panic!("{marker}: expected BadWait, got {other:?}"),
            }
        }
        let note = describe_rejects(&[ScheduleReject::BadWait("x".into())]);
        assert!(note.contains("wait=") && note.contains("前面"), "{note}");
    }

    #[test]
    fn a_space_inside_a_wait_or_pick_value_does_not_start_the_instruction() {
        let req = one("[KAGE_SCHEDULE: in=10m, wait=file:/tmp/build do=ready, say=好了]").unwrap();
        assert_eq!(req.wait, vec![crate::cron::ready::WaitCond::File("/tmp/build do=ready".into())]);
        assert!(req.notify_only, "{req:?}");
        assert_eq!(req.instruction, "好了");
        let req = one("[KAGE_SCHEDULE: in=1d, pick=要 do=x|不要, say=要不要？]").unwrap();
        assert_eq!(req.picks, vec!["要 do=x".to_string(), "不要".to_string()]);
        // 沒寫逗號、只用空白隔開的時間欄位照舊。
        let req = one("[KAGE_SCHEDULE: in=2h do=寫週報]").unwrap();
        assert_eq!(req.instruction, "寫週報");
        assert!(!req.notify_only);
    }

    #[test]
    fn a_wait_written_after_do_is_refused_not_swallowed_into_the_instruction() {
        for marker in [
            "[KAGE_SCHEDULE: in=1h, do=重跑測試, wait=file:/srv/out/done]",
            "[KAGE_SCHEDULE: in=1h, say=報告好了嗎？, wait=job:#3]",
        ] {
            assert!(matches!(one(marker), Err(ScheduleReject::BadWait(_))), "{marker}");
        }
        let misspelt = one("[KAGE_SCHEDULE: in=10m, do=重跑, wait=flie:/tmp/done]");
        assert!(matches!(misspelt, Err(ScheduleReject::BadWait(_))), "種類拼錯也不能吞進指令：{misspelt:?}");
        let no_colon = one("[KAGE_SCHEDULE: in=10m, do=整理報告, wait=soon]");
        assert!(matches!(no_colon, Err(ScheduleReject::BadWait(_))), "沒有冒號也不能吞進指令：{no_colon:?}");
        // 只是提到這個字的不算。
        let req = one("[KAGE_SCHEDULE: in=1h, do=把 wait= 的寫法寫進文件]").unwrap();
        assert!(req.wait.is_empty());
        assert!(req.instruction.contains("wait="));
    }
}
