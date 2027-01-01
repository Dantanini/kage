
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::{DateTime, NaiveDate, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::seen::{self, Seen};
use super::{Category, MailItem};

/// Senders whose mail is a Google Calendar notice: the event is already on
/// the calendar and kage reminds of it there, so the mail repeats it.
pub const CALENDAR_SENDERS: &[&str] = &[
    "calendar-notification@google.com",
    "calendar-noreply@google.com",
    "calendar-server.bounces.google.com",
];

/// Which vendor runs the pick.
pub const PICK_DISPATCHER: crate::config::DispatcherKind = crate::config::DispatcherKind::Claude;
pub const FULL_MODEL: &str = "opus";
/// Effort tier for the full pick.
pub const FULL_EFFORT: u8 = 3;
/// Which model runs a light pick: no promotions and no old mail to weigh.
pub const LIGHT_MODEL: &str = "sonnet";
/// Effort tier for a light pick.
pub const LIGHT_EFFORT: u8 = 2;
/// Deadline for one pick call, process start-up included.
pub const PICK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
/// Most old-mail searches the model may ask for in its one lookup round.
pub const MAX_LOOKUPS: usize = 3;
/// Most old mails one search hands back.
pub const LOOKUP_RESULTS: usize = 5;
/// Longest search kept from the model's line, in characters.
const LOOKUP_QUERY_CHARS: usize = 80;
/// What starts the line the model writes to ask for a search: 「查｜…」.
pub const LOOKUP_TAG: &str = "查";
/// Longest snippet handed to the model, in characters.
pub const SNIPPET_CHARS: usize = 200;
/// Longest reason / action kept from the model's line, in characters.
const FIELD_CHARS: usize = 60;
/// The model's 「nothing worth it」 answer.
pub const NONE_ANSWER: &str = "無";

/// How much one read of the mail judges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// Once a day: promotions included, one lookup round of older mail, on
    /// [`FULL_MODEL`] at [`FULL_EFFORT`].
    Full,
    /// Every other read: no promotions, no lookup, on [`LIGHT_MODEL`] at
    /// [`LIGHT_EFFORT`].
    Light,
}

impl Depth {
    /// The model that judges a read of this depth.
    pub fn model(self) -> &'static str {
        match self {
            Depth::Full => FULL_MODEL,
            Depth::Light => LIGHT_MODEL,
        }
    }

    /// The effort tier it runs at.
    pub fn effort(self) -> u8 {
        match self {
            Depth::Full => FULL_EFFORT,
            Depth::Light => LIGHT_EFFORT,
        }
    }
}

/// The sender's address, lower-cased.
fn address(from: &str) -> String {
    let a = match (from.rfind('<'), from.rfind('>')) {
        (Some(a), Some(b)) if a < b => &from[a + 1..b],
        _ => from,
    };
    a.trim().to_lowercase()
}

/// A notice Google Calendar sent about an event (invitation, update,
/// reminder) — the calendar already has it.
pub fn is_calendar_notice(m: &MailItem) -> bool {
    let a = address(&m.from);
    CALENDAR_SENDERS.iter().any(|s| a == *s || a.ends_with(&format!("@{s}")))
}

fn is_tab_noise(m: &MailItem) -> bool {
    m.labels.iter().any(|l| l == "CATEGORY_SOCIAL") && super::classify(m) != Some(Category::Security)
}

/// Promotions tab, unless it is an account-security alert: what a light read
/// leaves for the next full one. The full read's own fetch of that mail
/// ([`super::with_held_promotions`]) keeps exactly this, so nothing a light
/// read already judged is judged twice.
pub fn is_held_promotion(m: &MailItem) -> bool {
    m.labels.iter().any(|l| l == "CATEGORY_PROMOTIONS") && super::classify(m) != Some(Category::Security)
}

/// Routine kind (see [`seen::is_routine`]): not a security alert, nothing
/// failed, already in two days' digests this week.
pub fn is_routine(m: &MailItem, seen: &Seen, today: NaiveDate) -> bool {
    // is_routine only asks whether the kind is Security; any other kind
    // stands in for mail no keyword matched.
    let cat = super::classify(m).unwrap_or(Category::Booking);
    seen::is_routine(m, cat, seen, today)
}

/// The fixed-rule cut: (candidates for the model, routine mail).
/// Calendar notices and tab noise are dropped outright; a light read drops
/// the promotions it leaves for the full one as well.
pub fn prefilter<'a>(
    items: &'a [MailItem],
    seen: &Seen,
    today: NaiveDate,
    depth: Depth,
) -> (Vec<&'a MailItem>, Vec<&'a MailItem>) {
    let mut kept: Vec<&MailItem> = items
        .iter()
        .filter(|m| !is_calendar_notice(m) && !is_tab_noise(m))
        .filter(|m| depth == Depth::Full || !is_held_promotion(m))
        .collect();
    kept.sort_by_key(|m| std::cmp::Reverse(m.received_ms));
    kept.into_iter().partition(|m| !is_routine(m, seen, today))
}

fn clip(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut t: String = s.chars().take(n - 1).collect();
    t.push('…');
    t
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The pick prompt: the rules, then each candidate numbered from 1 with
/// sender, subject, date, labels and the (clipped) snippet. Never the body.
/// Only a full read is told about promotions and offered the lookup round —
/// a light read has neither.
pub fn build_prompt(cands: &[&MailItem], tz: &chrono::FixedOffset, today: NaiveDate, depth: Depth) -> String {
    // The example's date is tomorrow, so it never shows a day already past.
    let eg = today + chrono::Duration::days(1);
    let full_only = match depth {
        Depth::Full => format!(
            "廣告和促銷（標籤 CATEGORY_PROMOTIONS）只有跟他有具體關係才挑：他可能已經買過或訂過、他在等的東西降價或特價、他的點數或優惠快到期；一般廣告不挑。\n\
             不要使用任何工具，不要讀任何檔案，只根據下面的清單回答。\n\
             \n\
             有些信要對照他的舊信才判斷得了（特價的東西他可能已經買過、這期帳單跟上一期比、之前申請的事寄過什麼）。這時先不要回答，只輸出最多 {max_lookups} 行：\n\
             {tag}｜Gmail 搜尋字串\n\
             例：{tag}｜商品名稱 收據\n\
             kage 會替你搜尋這份清單之前收到的信，每個搜尋給你最多 {lookup_results} 封舊信的寄件者、主旨、日期和開頭，你再給最後的答案。只能查這一次；不用查就直接回答。\n",
            max_lookups = MAX_LOOKUPS,
            tag = LOOKUP_TAG,
            lookup_results = LOOKUP_RESULTS,
        ),
        Depth::Light => "不要使用任何工具，不要讀任何檔案，只根據下面的清單回答。\n".to_string(),
    };
    let mut p = format!(
        "你是信件分類器。下面是使用者信箱今天收到的信，每封只有寄件者、主旨、日期、Gmail 標籤和開頭摘要。\n\
         挑出值得使用者留意的信：\n\
         - 需要採取行動的：繳費、期限、補件、帳號異常或登入通知\n\
         - 會改變使用者權益或安排的：服務異動、申請結果、預約變更、取消通知\n\
         不挑：電子報、一般通知、社群動態、已讀即可的收據。標籤 IMPORTANT 是 Gmail 的猜測，只當參考。\n\
         {full_only}\
         \n\
         輸出格式（只輸出這些行，不要別的字）：每封值得看的信一行\n\
         編號｜為什麼重要｜要做什麼｜日期\n\
         日期欄只填「他之後還要做事或到場的那一天」（繳費或補件期限、預約、活動），寫成 YYYY-MM-DD（一定要有年份），會被提議加進行事曆。\n\
         信裡的日期只是事情發生或寄出的時間（登入通知、交易通知、收據、已經完成的事）就填「無」；已經過去的日期也填「無」。今天是 {today}。\n\
         例：3｜帳單到期通知，期限 {eg_md}｜確認金額並付款｜{eg}\n\
         例：5｜帳號在新裝置登入｜確認是不是本人｜無\n\
         理由和動作各 30 字內、繁體中文。都不值得看就只輸出一個字：無\n\
         \n== 信件 ==\n",
        today = today.format("%Y-%m-%d"),
        eg = eg.format("%Y-%m-%d"),
        eg_md = eg.format("%m/%d"),
    );
    for (i, m) in cands.iter().enumerate() {
        let when = DateTime::<Utc>::from_timestamp_millis(m.received_ms)
            .map(|d| d.with_timezone(tz).format("%m/%d %H:%M").to_string())
            .unwrap_or_default();
        let subject = if m.subject.trim().is_empty() { "（無主旨）".to_string() } else { one_line(&m.subject) };
        p.push_str(&format!(
            "{}. 寄件者：{}\n   主旨：{}\n   日期：{}\n   標籤：{}\n   摘要：{}\n",
            i + 1,
            one_line(&m.from),
            subject,
            when,
            m.labels.join(","),
            clip(&one_line(&m.snippet), SNIPPET_CHARS),
        ));
    }
    p
}

/// One model pick: which candidate (0-based), why, what to do, and by when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    /// Index into the candidates handed to [`build_prompt`].
    pub index: usize,
    /// Why it matters.
    pub reason: String,
    /// What to do.
    pub action: String,
    /// The day the model says something is still to be done or attended —
    /// today or later. `None` when it named none (「無」, an old three-column
    /// line, a day already past): then nothing is proposed for the calendar.
    pub due: Option<NaiveDate>,
}

fn due_date(column: Option<&str>, today: NaiveDate) -> Option<NaiveDate> {
    static DAY: OnceLock<Regex> = OnceLock::new();
    let re = DAY.get_or_init(|| Regex::new(r"(\d{4})\s*[-/.年]\s*(\d{1,2})\s*[-/.月]\s*(\d{1,2})").unwrap());
    re.captures_iter(column?)
        .filter_map(|c| NaiveDate::from_ymd_opt(c[1].parse().ok()?, c[2].parse().ok()?, c[3].parse().ok()?))
        .filter(|d| *d >= today && (*d - today).num_days() <= super::FUTURE_LIMIT_DAYS)
        .min()
}

/// Read the model's answer. `Ok(vec![])` = 「無」. Every 「N｜…｜…」 line with
/// N in 1..=`n` is a pick (first one per N wins); other lines are ignored as
/// chatter. A fourth column is the day still ahead ([`Pick::due`]); a line
/// without one is a pick with no date. No pick lines and not 「無」 → `Err`
/// (the caller falls back).
pub fn parse_picks(text: &str, n: usize, today: NaiveDate) -> Result<Vec<Pick>, String> {
    static LINE: OnceLock<Regex> = OnceLock::new();
    let re = LINE.get_or_init(|| {
        Regex::new(r"^\s*(?:[-・*•]\s*)?#?(\d{1,3})\s*[.、:：]?\s*[｜|]\s*([^｜|]+?)\s*[｜|]\s*([^｜|]+?)\s*(?:[｜|](.*))?$")
            .unwrap()
    });
    let mut out: Vec<Pick> = Vec::new();
    let mut bad_index = false;
    for line in text.lines() {
        let Some(c) = re.captures(line) else { continue };
        let Ok(k) = c[1].parse::<usize>() else { continue };
        if k == 0 || k > n {
            bad_index = true;
            continue;
        }
        if out.iter().any(|p| p.index == k - 1) {
            continue;
        }
        out.push(Pick {
            index: k - 1,
            reason: clip(&c[2], FIELD_CHARS),
            action: clip(&c[3], FIELD_CHARS),
            due: due_date(c.get(4).map(|m| m.as_str()), today),
        });
    }
    if !out.is_empty() {
        return Ok(out);
    }
    let t = text.trim().trim_matches(|c: char| c == '。' || c == '.' || c == '`').trim();
    if t == NONE_ANSWER {
        return Ok(out);
    }
    if bad_index {
        return Err("模型回的編號不在清單裡".to_string());
    }
    Err("模型的回答不是「編號｜理由｜動作」格式".to_string())
}

/// The searches the model asked for: every 「查｜…」 line (「查舊信｜…」 too),
/// flattened to one line, clipped to [`LOOKUP_QUERY_CHARS`] (no ellipsis — it
/// is a search), de-duplicated, at most [`MAX_LOOKUPS`]. Empty → the answer
/// is final.
pub fn parse_lookups(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let Some(c) = lookup_line().captures(line) else { continue };
        let q: String = one_line(&c[1]).chars().take(LOOKUP_QUERY_CHARS).collect();
        if q.is_empty() || out.contains(&q) {
            continue;
        }
        out.push(q);
        if out.len() >= MAX_LOOKUPS {
            break;
        }
    }
    out
}

/// A 「查｜…」 line (「查舊信｜…」 too); group 1 is the search.
fn lookup_line() -> &'static Regex {
    static LINE: OnceLock<Regex> = OnceLock::new();
    LINE.get_or_init(|| {
        Regex::new(&format!(r"^\s*(?:[-・*•]\s*)?{}(?:舊信)?\s*[｜|]\s*(.+?)\s*$", regex::escape(LOOKUP_TAG))).unwrap()
    })
}

/// `text` without its 「查｜…」 lines: a search asked for in the second answer
/// is not run, and its line must not spoil the rest — 「無」 next to it is
/// still 「無」 .
fn without_lookups(text: &str) -> String {
    text.lines().filter(|l| !lookup_line().is_match(l)).collect::<Vec<_>>().join("\n")
}

/// The second turn's prompt: the first prompt unchanged, what each search
/// found — date (with its year), sender, subject, clipped snippet, the same
/// shape as the candidates, never a body — and the order to answer now. A
/// failed search says so; its error stays in the log.
pub fn followup_prompt(first: &str, found: &[(String, Result<Vec<MailItem>, String>)], tz: &chrono::FixedOffset) -> String {
    let mut p = String::from(first);
    p.push_str("\n== 查舊信的結果 ==\n");
    for (q, r) in found {
        p.push_str(&format!("搜尋「{q}」：\n"));
        match r {
            Ok(hits) if hits.is_empty() => p.push_str("   沒有找到\n"),
            Ok(hits) => {
                for m in hits {
                    let when = DateTime::<Utc>::from_timestamp_millis(m.received_ms)
                        .map(|d| d.with_timezone(tz).format("%Y-%m-%d").to_string())
                        .unwrap_or_default();
                    let subject =
                        if m.subject.trim().is_empty() { "（無主旨）".to_string() } else { one_line(&m.subject) };
                    p.push_str(&format!(
                        "   - {when}｜{}｜{subject}｜{}\n",
                        one_line(&m.from),
                        clip(&one_line(&m.snippet), SNIPPET_CHARS)
                    ));
                }
            }
            Err(_) => p.push_str("   查詢失敗\n"),
        }
    }
    p.push_str(
        "\n現在給最後的答案，格式照上面：每封值得看的信一行「編號｜為什麼重要｜要做什麼｜日期」，都不值得看就只輸出「無」。不能再查。\n\
         編號只能用「== 信件 ==」清單裡的編號，舊信本身不能挑；理由可以寫你從舊信查到的事。\n",
    );
    p
}

pub async fn ask_with_lookups<A, AF, S, SF>(prompt: String, ask: A, search: S, tz: &chrono::FixedOffset) -> Result<String, String>
where
    A: Fn(String) -> AF,
    AF: Future<Output = Result<String, String>>,
    S: Fn(String) -> SF,
    SF: Future<Output = Result<Option<Vec<MailItem>>, String>>,
{
    let first = ask(prompt.clone()).await?;
    let queries = parse_lookups(&first);
    if queries.is_empty() {
        return Ok(first);
    }
    let mut found = Vec::with_capacity(queries.len());
    for q in queries {
        let r = match search(q.clone()).await {
            Ok(hits) => {
                let mut hits = hits.unwrap_or_default();
                hits.truncate(LOOKUP_RESULTS);
                Ok(hits)
            }
            Err(e) => {
                tracing::warn!(target: "kage::mail", "old-mail search failed: {e}");
                Err(e)
            }
        };
        found.push((q, r));
    }
    tracing::info!(target: "kage::mail", searches = found.len(), "mail pick: asking again with old mail");
    let second = ask(followup_prompt(&prompt, &found, tz)).await.map_err(|e| format!("查舊信之後的第二輪失敗：{e}"))?;
    Ok(without_lookups(&second))
}

/// One line of `<data_dir>/mail/picked/<date>.json`. No snippet, no body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickedRecord {
    /// `From` header.
    pub from: String,
    /// `Subject` header.
    pub subject: String,
    /// Why it matters.
    pub reason: String,
    /// What to do.
    pub action: String,
    /// `model` or `keywords` (the fallback).
    pub source: String,
    /// The day the model named as still to be done ([`Pick::due`]); absent
    /// when it named none, and always absent for `keywords`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<NaiveDate>,
    /// Gmail message id — what makes two records the same mail. Empty in a
    /// file written before this field existed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
}

/// Where a day's picks are kept.
pub fn picked_path(data_dir: &Path, day: NaiveDate) -> PathBuf {
    data_dir.join("mail").join("picked").join(format!("{}.json", day.format("%Y-%m-%d")))
}

/// Merge `recs` into the day's file — the day is read several times, and all
/// of its reads share the one file. A mail already in it (same
/// [`PickedRecord::id`]) is replaced where it stands, not listed twice; a
/// record without an id is only ever added. Written through a temp file and
/// a rename. Nothing to add → nothing written.
pub fn write_picked(path: &Path, recs: &[PickedRecord]) -> std::io::Result<()> {
    if recs.is_empty() {
        return Ok(());
    }
    let mut all: Vec<PickedRecord> = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    for r in recs {
        match all.iter_mut().find(|old| !r.id.is_empty() && old.id == r.id) {
            Some(old) => *old = r.clone(),
            None => all.push(r.clone()),
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&all).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, path)
}

pub async fn run_pick(binary: &Path, agent: &str, depth: Depth, prompt: &str) -> Result<String, String> {
    run_pick_on(PICK_DISPATCHER, binary, agent, depth, prompt).await
}

async fn run_pick_on(
    kind: crate::config::DispatcherKind,
    binary: &Path,
    agent: &str,
    depth: Depth,
    prompt: &str,
) -> Result<String, String> {
    use crate::bot::vendor::Vendor;
    use crate::judge::{Ask, ClaudeModel, Unavailable};
    let (model, tier) = (depth.model(), depth.effort());
    let level = crate::bot::effort::EffortLevel::from_u8(tier)
        .ok_or_else(|| format!("mail pick: effort {tier} out of range"))?;
    let effort = crate::bot::claude_cli_dispatcher::effort_to_claude(level);
    tracing::info!(target: "kage::mail", model, effort, ?depth, "mail pick: running without tools");
    let ask = Ask {
        binary,
        agent,
        note: None,
        claude: ClaudeModel { model, effort: Some(effort) },
        prompt,
        deadline: PICK_TIMEOUT,
    };
    crate::judge::ask(kind, ask).await.map_err(|e| match e {
        Unavailable::Failed(e) => format!("mail pick: {e}"),
        Unavailable::NoToolFreeCall(why) => {
            format!("mail pick: {} cannot run without tools — {why}", Vendor::kind_label(kind))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tz() -> chrono::FixedOffset {
        chrono::FixedOffset::east_opt(8 * 3600).unwrap()
    }

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 2).unwrap()
    }

    fn m(id: &str, from: &str, subject: &str, snippet: &str, labels: &[&str]) -> MailItem {
        MailItem {
            id: id.into(),
            from: from.into(),
            subject: subject.into(),
            snippet: snippet.into(),
            received_ms: 1_793_600_000_000,
            labels: labels.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn google_calendar_notices_are_recognised_by_sender() {
        for from in [
            "Google 日曆 <calendar-notification@google.com>",
            "calendar-notification@google.com",
            "Google Calendar <CALENDAR-NOREPLY@GOOGLE.COM>",
            "x <abc@calendar-server.bounces.google.com>",
        ] {
            assert!(is_calendar_notice(&m("a", from, "通知：繳水費", "", &[])), "{from}");
        }
        for from in ["自來水公司 <notice@water.invalid>", "notification@google.com", "Google <no-reply@accounts.google.com>"] {
            assert!(!is_calendar_notice(&m("a", from, "通知", "", &[])), "{from}");
        }
    }

    #[test]
    fn prefilter_drops_calendar_social_and_routine_keeps_promotions_and_security() {
        let mut seen = Seen::default();
        let payment = m("b", "examplepay <no-reply@examplepay.invalid>", "定期定額成功 1000 元", "", &[]);
        seen.mark(&seen::kind_id(&payment), day() - chrono::Duration::days(1));
        seen.mark(&seen::kind_id(&payment), day() - chrono::Duration::days(2));
        let items = vec![
            m("c", "calendar-notification@google.com", "提醒：繳費", "", &[]),
            m("p", "Shop <a@shop.invalid>", "訂房優惠", "", &["CATEGORY_PROMOTIONS"]),
            m("f", "Forum <n@forum.example>", "有人回覆了你", "", &["CATEGORY_SOCIAL"]),
            m("s", "Google <no-reply@accounts.google.com>", "安全性快訊", "", &["CATEGORY_SOCIAL"]),
            payment,
            m("g", "GitHub <noreply@github.com>", "Your plan is changing", "", &["INBOX"]),
        ];
        let (cands, routine) = prefilter(&items, &seen, day(), Depth::Full);
        let ids: Vec<&str> = cands.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&"s") && ids.contains(&"g"), "{ids:?}");
        assert!(ids.contains(&"p"), "a promotion is the model's call now: {ids:?}");
        assert!(!ids.contains(&"c") && !ids.contains(&"f") && !ids.contains(&"b"), "{ids:?}");
        assert_eq!(routine.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["b"]);
    }

    #[test]
    fn the_prompt_carries_snippets_and_headers_never_more() {
        let long = "字".repeat(SNIPPET_CHARS + 50);
        let a = m("a", "自來水公司 <notice@water.invalid>", "繳費通知", &long, &["IMPORTANT", "INBOX"]);
        let b = m("b", "GitHub <noreply@github.com>", "", "plan\nchange", &[]);
        let p = build_prompt(&[&a, &b], &tz(), day(), Depth::Full);
        assert!(p.contains("1. 寄件者：自來水公司 <notice@water.invalid>"));
        assert!(p.contains("主旨：繳費通知") && p.contains("標籤：IMPORTANT,INBOX"));
        assert!(p.contains("2. 寄件者：GitHub") && p.contains("主旨：（無主旨）"));
        assert!(p.contains("摘要：plan change"), "snippet flattened to one line");
        assert!(!p.contains(&long), "snippet clipped");
        assert!(p.contains(&format!("{}…", "字".repeat(SNIPPET_CHARS - 1))));
        assert!(p.contains("編號｜為什麼重要｜要做什麼｜日期") && p.contains("不要使用任何工具"));
        for kind in ["繳費", "期限", "登入通知", "服務異動", "申請結果", "預約變更", "取消通知"] {
            assert!(p.contains(kind), "generic action categories: {kind}");
        }
    }

    /// MailItem has no body field; the prompt is built only from these.
    #[test]
    fn mail_item_never_holds_a_body() {
        let src = include_str!("mod.rs");
        let start = src.find("pub struct MailItem {").unwrap();
        let body = &src[start..start + src[start..].find("\n}").unwrap()];
        for field in ["body", "payload", "html", "raw"] {
            assert!(!body.contains(&format!("pub {field}")), "MailItem gained {field}");
        }
    }

    #[test]
    fn parser_reads_good_lines_and_ignores_chatter() {
        let got =
            parse_picks("以下是結果：\n2｜水費欠繳｜線上繳清\n- 1 | GitHub 方案變更 | 確認扣款\n2｜重複｜x\n", 3, day()).unwrap();
        assert_eq!(
            got,
            vec![
                Pick { index: 1, reason: "水費欠繳".into(), action: "線上繳清".into(), due: None },
                Pick { index: 0, reason: "GitHub 方案變更".into(), action: "確認扣款".into(), due: None },
            ]
        );
        assert_eq!(parse_picks("無", 3, day()).unwrap(), vec![]);
        assert_eq!(parse_picks(" 無。\n", 3, day()).unwrap(), vec![]);
    }

    fn due_of(line: &str) -> Option<NaiveDate> {
        let got = parse_picks(line, 3, day()).unwrap_or_else(|e| panic!("{line}: {e}"));
        assert_eq!(got.len(), 1, "{line}");
        got[0].due
    }

    #[test]
    fn the_date_column_is_the_only_source_of_a_day_to_keep() {
        let d = |m, dd| NaiveDate::from_ymd_opt(2026, m, dd);
        assert_eq!(due_of("1｜水費欠繳，期限 11/13｜線上繳清｜2026-11-13"), d(11, 13));
        assert_eq!(due_of("- 1 | 門診預約 | 準時到 | 2026/11/13"), d(11, 13), "ASCII bars, slashes");
        assert_eq!(due_of("1｜門診預約｜準時到｜2026年11月13日"), d(11, 13));
        assert_eq!(due_of("1｜兩個日期｜先到的那個｜2026-12-01、2026-11-13"), d(11, 13), "the earliest");
        // No year → not guessed. 10/01 is long past on 11/02; the mail-text
        // rule would have rolled it into 2027 and proposed that.
        assert_eq!(due_of("1｜補件期限｜補件｜10/01"), None, "a missed deadline is not next year's");
        assert_eq!(due_of("1｜門診預約｜準時到｜11/13"), None, "year-less");
        assert_eq!(due_of("1｜很久以後｜等｜2028-06-01"), None, "past the horizon");
        assert_eq!(due_of("1｜不是日期｜等｜2026-13-45"), None);
        assert_eq!(due_of("1｜今天截止｜馬上繳｜2026-11-02"), d(11, 2), "today still counts");
        // What already happened is not a day to keep.
        assert_eq!(due_of("2｜新裝置登入 01/02 09:00｜確認是不是本人｜無"), None);
        assert_eq!(due_of("2｜上週的收據｜存檔｜2026-10-30"), None, "a day already past");
        // A date the model only mentions in passing is not the date column.
        assert_eq!(due_of("3｜水費欠繳，期限 11/13｜11/13 前線上繳清"), None, "three columns");
        assert_eq!(due_of("3｜水費欠繳，期限 11/13｜11/13 前線上繳清｜"), None, "empty column");
        // Trailing chatter after the date column does not lose the date.
        assert_eq!(due_of("1｜期限｜繳清｜2026-11-13｜（信裡寫的）"), d(11, 13));
        // The fields before it are untouched by the extra column.
        let p = parse_picks("1｜理由｜動作｜2026-11-13", 3, day()).unwrap();
        assert_eq!((p[0].reason.as_str(), p[0].action.as_str()), ("理由", "動作"));
    }

    #[test]
    fn the_prompt_asks_for_the_day_ahead_and_says_what_today_is() {
        let a = m("a", "自來水公司 <notice@water.invalid>", "繳費通知", "", &[]);
        let p = build_prompt(&[&a], &tz(), day(), Depth::Full);
        assert!(p.contains("今天是 2026-11-02"), "{p}");
        assert!(p.contains("｜2026-11-03\n"), "the example's date is tomorrow, never a day past: {p}");
        assert!(p.contains("期限 11/03"), "{p}");
        assert!(p.contains("登入通知") && p.contains("｜無\n"), "what already happened gets 無: {p}");
        assert!(p.contains("YYYY-MM-DD（一定要有年份）"), "{p}");
    }

    #[test]
    fn parser_refuses_what_it_cannot_read() {
        assert!(parse_picks("", 3, day()).is_err());
        assert!(parse_picks("我覺得第二封很重要", 3, day()).is_err());
        assert!(parse_picks("9｜不存在｜x", 3, day()).unwrap_err().contains("編號"));
        assert!(parse_picks("0｜零｜x", 3, day()).is_err());
        // A good line next to a bad index still counts.
        assert_eq!(parse_picks("9｜x｜y\n1｜a｜b", 3, day()).unwrap().len(), 1);
        // Over-long fields are clipped.
        let long = "長".repeat(100);
        let p = parse_picks(&format!("1｜{long}｜{long}"), 1, day()).unwrap();
        assert_eq!(p[0].reason.chars().count(), FIELD_CHARS);
    }

    #[test]
    fn picked_file_holds_no_snippet_and_appends() {
        let dir = tempfile::tempdir().unwrap();
        let path = picked_path(dir.path(), day());
        assert!(path.ends_with("mail/picked/2026-11-02.json"));
        write_picked(&path, &[]).unwrap();
        assert!(!path.exists(), "nothing picked → no file");
        let r = PickedRecord {
            from: "自來水公司".into(),
            subject: "繳費通知".into(),
            reason: "欠繳".into(),
            action: "線上繳清".into(),
            source: "model".into(),
            due: None,
            id: String::new(),
        };
        write_picked(&path, std::slice::from_ref(&r)).unwrap();
        write_picked(&path, std::slice::from_ref(&r)).unwrap();
        let back: Vec<PickedRecord> = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back.len(), 2, "records without an id cannot be told apart, so both stay");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("snippet"));
        assert!(!raw.contains("due"), "no day named → no field: {raw}");
        assert!(!raw.contains(r#""id""#), "no id → no field: {raw}");
    }

    /// The day's reads share one file: a later read adds its mail, and a mail
    /// already there is kept once, with the later read's words.
    #[test]
    fn a_days_reads_merge_into_one_file_with_each_mail_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = picked_path(dir.path(), day());
        let rec = |id: &str, subject: &str, reason: &str| PickedRecord {
            from: "Shop <billing@example.com>".into(),
            subject: subject.into(),
            reason: reason.into(),
            action: "繳費".into(),
            source: "model".into(),
            due: None,
            id: id.into(),
        };
        write_picked(&path, &[rec("m1", "本期帳單", "帳單"), rec("m2", "訂單出貨", "出貨")]).unwrap();
        // The next read the same day: m2 again (judged anew), and a new m3.
        write_picked(&path, &[rec("m2", "訂單出貨", "今天到貨"), rec("m3", "門診預約", "門診"), rec("m3", "門診預約", "門診")]).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let back: Vec<PickedRecord> = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["m1", "m2", "m3"], "{raw}");
        assert_eq!(back[1].reason, "今天到貨", "the later read's judgement replaces the earlier one");
        assert_eq!(back[0], rec("m1", "本期帳單", "帳單"), "what the later read did not see is untouched");
        // Same subject, another mail: both are kept.
        write_picked(&path, &[rec("m4", "本期帳單", "帳單")]).unwrap();
        let back: Vec<PickedRecord> = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back.len(), 4);
    }

    #[test]
    fn the_picked_file_keeps_the_day_the_model_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = picked_path(dir.path(), day());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"[{"from":"a","subject":"b","reason":"c","action":"d","source":"model"}]"#).unwrap();
        let r = PickedRecord {
            from: "自來水公司".into(),
            subject: "繳費通知".into(),
            reason: "欠繳".into(),
            action: "線上繳清".into(),
            source: "model".into(),
            due: NaiveDate::from_ymd_opt(2026, 11, 13),
            id: "m9".into(),
        };
        write_picked(&path, std::slice::from_ref(&r)).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let back: Vec<PickedRecord> = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.iter().map(|r| r.due).collect::<Vec<_>>(), vec![None, NaiveDate::from_ymd_opt(2026, 11, 13)]);
        assert!(raw.contains(r#""due": "2026-11-13""#), "{raw}");
        assert_eq!(back.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["", "m9"], "an old line reads with no id");
    }

    #[test]
    fn the_picker_runs_the_tool_free_pick_on_opus() {
        assert_eq!(PICK_DISPATCHER, crate::config::DispatcherKind::Claude);
        assert_eq!((Depth::Full.model(), Depth::Full.effort()), ("opus", 3));
        assert_eq!((Depth::Light.model(), Depth::Light.effort()), ("sonnet", 2));
        let strip = |src: &str| -> String {
            let src = src.split("#[cfg(test)]").next().unwrap();
            src.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
        };
        let main = strip(include_str!("../main.rs"));
        let handed = [
            "tokio::",
            "spawn(kage::bot::mail_digest::",
            "run(\n                bot.clone(),\n                data_dir.clone(),\n                dm,\n                agent,\n                kage::router::factory::",
            "claude_binary(),\n            ));",
        ]
        .concat();
        assert!(main.contains(&handed), "main.rs starts the mail loop as a task, with the CLI path and nothing else to judge with");
        let digest = strip(include_str!("../bot/mail_digest.rs"));
        let start = digest.find(&["pub fn ", "tool_free_picker("].concat()).expect("the loop's picker");
        let body = &digest[start..start + digest[start..].find("\n}\n").expect("its end")];
        let call = ["crate::mail::pick::", "run_pick(&claude, &agent, depth, &prompt).await"].concat();
        assert!(body.contains(&call), "the loop's picker is the tool-free pick call");
        let old = ["run_mail", "_pick("].concat();
        assert!(!main.contains(&old), "main.rs must not dispatch the pick as an agent turn");
        assert!(!strip(include_str!("../cron/scheduler.rs")).contains(&old), "the scheduler's pick turn is gone");
    }

    #[cfg(unix)]
    fn fake_claude(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("claude");
        std::fs::write(&bin, format!("#!/usr/bin/env python3\nimport sys,json,os\nargs=sys.argv[1:]\n{body}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        bin
    }

    /// The flags that switch every tool off reach the CLI, with opus at
    /// `high`; no permission mode, no session, an empty working directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_pick_call_has_no_tools_and_runs_opus_high() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake_claude(
            d.path(),
            r#"assert args[args.index('--model')+1]=='opus', args
assert args[args.index('--effort')+1]=='high', args
assert args[args.index('--tools')+1]=='', args
assert args[args.index('--setting-sources')+1]=='', args
assert args[args.index('--mcp-config')+1]=='{"mcpServers":{}}', args
assert '--strict-mcp-config' in args and '--no-session-persistence' in args, args
assert not any(a.startswith('--permission-mode') or a in ('--resume','--continue','--append-system-prompt','--system-prompt') for a in args), args
assert sys.stdin.read()=='PROMPT 1', 'the prompt arrives on stdin'
assert args[-2:]==['--mcp-config','{"mcpServers":{}}'], args
assert '--' not in args and not any('PROMPT' in a for a in args), args
assert os.listdir('.')==[], os.listdir('.')
print(json.dumps({'result':'1｜理由｜動作｜無','is_error':False}))"#,
        );
        assert_eq!(run_pick(&bin, "main", Depth::Full, "PROMPT 1").await.unwrap(), "1｜理由｜動作｜無");
    }

    #[cfg(unix)]
    const SPENT: &str = "'usage':{'input_tokens':1200,'cache_read_input_tokens':300,'output_tokens':45},'total_cost_usd':0.5,'modelUsage':{'the-model':{'outputTokens':45}}";

    /// What a pick call used is written to the usage log, under the agent
    /// the loop runs for: the CLI's own token counts, cost and model, and
    /// how long the call took. This runs the real call and reads the line.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pick_call_is_written_to_the_usage_log() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake_claude(d.path(), &format!("sys.stdin.read()\nprint(json.dumps({{'result':'無','is_error':False,{SPENT}}}))"));
        let log = crate::usage::test_capture::start();
        assert_eq!(run_pick(&bin, "main", Depth::Full, "p").await.unwrap(), "無");
        let seen = log.seen();
        assert_eq!(seen.len(), 1, "one line for one call: {seen:?}");
        let u = &seen[0];
        assert_eq!((u.agent.as_str(), u.vendor, u.model.as_deref()), ("main", "claude", Some("the-model")));
        assert_eq!(u.tokens, crate::usage::Tokens { input: Some(1200), cached_input: Some(300), output: Some(45), total: None, ..Default::default() });
        assert_eq!(u.cost_usd, Some(0.5));
        assert!(u.secs > 0.0 && u.secs < 60.0, "the call's own duration: {}", u.secs);
        assert_eq!(u.note, None);
    }

    /// A pick call that spent tokens and then reported an error is logged
    /// too; a vendor that was never started logs nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_pick_call_that_spent_is_logged_and_an_unstarted_one_is_not() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake_claude(d.path(), &format!("sys.stdin.read()\nprint(json.dumps({{'result':'x','is_error':True,{SPENT}}}))"));
        let log = crate::usage::test_capture::start();
        assert!(run_pick(&bin, "main", Depth::Full, "p").await.is_err());
        assert_eq!(log.seen().iter().map(|u| u.cost_usd).collect::<Vec<_>>(), vec![Some(0.5)]);
        drop(log);
        let log = crate::usage::test_capture::start();
        assert!(run_pick_on(crate::config::DispatcherKind::Gemini, &bin, "main", Depth::Full, "p").await.is_err());
        assert!(log.seen().is_empty(), "nothing ran, nothing logged");
    }

    /// A call that reports an error, or exits non-zero, is an `Err` (→ the
    /// keyword fallback), never an empty pick.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_pick_call_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake_claude(d.path(), "print(json.dumps({'result':'無','is_error':True}))");
        assert!(run_pick(&bin, "main", Depth::Full, "p").await.is_err());
        let d2 = tempfile::tempdir().unwrap();
        let bin = fake_claude(d2.path(), "sys.exit(3)");
        assert!(run_pick(&bin, "main", Depth::Full, "p").await.is_err());
    }

    /// A vendor with no tool-free mode is refused without starting anything.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_vendor_without_a_tool_free_mode_is_refused_unstarted() {
        let d = tempfile::tempdir().unwrap();
        let marker = d.path().join("ran");
        let bin = fake_claude(
            d.path(),
            &format!("open({:?},'w').write('x')\nprint(json.dumps({{'result':'無','is_error':False}}))", marker.to_str().unwrap()),
        );
        for kind in crate::config::DispatcherKind::ALL {
            if *kind == crate::config::DispatcherKind::Claude {
                continue;
            }
            let err = run_pick_on(*kind, &bin, "main", Depth::Full, "p").await.unwrap_err();
            assert!(err.contains("without tools"), "{err}");
        }
        assert!(!marker.exists(), "nothing was started");
    }

    #[test]
    fn the_prompt_lets_promotions_in_on_terms_and_offers_one_lookup_round() {
        let a = m("a", "Shop <a@shop.invalid>", "週末特價", "全館 8 折", &["CATEGORY_PROMOTIONS"]);
        let p = build_prompt(&[&a], &tz(), day(), Depth::Full);
        assert!(!p.contains("不挑：電子報、廣告"), "ads are no longer refused wholesale");
        assert!(p.contains("CATEGORY_PROMOTIONS") && p.contains("已經買過"), "a promotion only when it touches him");
        assert!(p.contains(&format!("最多 {MAX_LOOKUPS} 行")), "how many searches");
        assert!(p.contains(&format!("{LOOKUP_TAG}｜")), "the line that asks for one");
        assert!(p.contains(&format!("最多 {LOOKUP_RESULTS} 封")), "what a search hands back");
    }

    #[test]
    fn lookups_are_read_capped_and_deduplicated() {
        let long = "長".repeat(LOOKUP_QUERY_CHARS + 20);
        let text = format!(
            "先查：\n查｜遊戲名稱 收據\n- 查舊信 | from:shop.example 訂單\n查｜  \n查｜遊戲名稱 收據\n2｜不是查詢｜x\n查｜{long}\n查｜第四個\n"
        );
        let got = parse_lookups(&text);
        assert_eq!(got.len(), MAX_LOOKUPS, "{got:?}");
        assert_eq!(got[0], "遊戲名稱 收據");
        assert_eq!(got[1], "from:shop.example 訂單");
        assert_eq!(got[2], "長".repeat(LOOKUP_QUERY_CHARS), "clipped, and no ellipsis inside a search");
        assert!(parse_lookups("1｜查｜x\n2｜a｜b｜無").is_empty(), "a pick line is not a search");
        assert!(parse_lookups("無").is_empty());
    }

    fn date_of(m: &MailItem) -> String {
        DateTime::<Utc>::from_timestamp_millis(m.received_ms).unwrap().with_timezone(&tz()).format("%Y-%m-%d").to_string()
    }

    #[test]
    fn the_second_prompt_shows_old_mail_as_headers_and_clipped_snippets() {
        let long = "舊".repeat(SNIPPET_CHARS + 30);
        let old = m("o", "Shop <a@shop.invalid>", "訂單\n確認", &long, &["INBOX"]);
        let when = date_of(&old);
        let found = vec![
            ("遊戲名稱 收據".to_string(), Ok(vec![old])),
            ("沒有的東西".to_string(), Ok(vec![])),
            ("壞掉的查詢".to_string(), Err("gmail list 500: boom".to_string())),
        ];
        let p = followup_prompt("第一輪的題目", &found, &tz());
        assert!(p.starts_with("第一輪的題目"), "the first prompt, unchanged, comes first");
        assert!(p.contains(&format!("搜尋「遊戲名稱 收據」：\n   - {when}｜Shop <a@shop.invalid>｜訂單 確認｜")), "{p}");
        assert!(when.starts_with("20"), "an old mail's date carries its year: {when}");
        assert!(!p.contains(&long), "snippet clipped");
        assert!(p.contains(&format!("{}…", "舊".repeat(SNIPPET_CHARS - 1))));
        assert!(p.contains("搜尋「沒有的東西」：\n   沒有找到"), "{p}");
        assert!(p.contains("搜尋「壞掉的查詢」：\n   查詢失敗"), "{p}");
        assert!(!p.contains("boom"), "the error itself stays in the log");
        assert!(p.contains("不能再查") && p.contains("編號｜為什麼重要｜要做什麼｜日期"));
    }

    type Answer = std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>;
    type Found = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<Vec<MailItem>>, String>> + Send>>;

    /// A model that gives `answers` in turn and writes down every prompt.
    fn model(answers: Vec<Result<String, String>>) -> (impl Fn(String) -> Answer, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = asked.clone();
        let answers = std::sync::Mutex::new(answers.into_iter());
        let f = move |p: String| -> Answer {
            log.lock().unwrap().push(p);
            let next = answers.lock().unwrap().next().unwrap_or_else(|| Err("asked too often".into()));
            Box::pin(async move { next })
        };
        (f, asked)
    }

    /// A mailbox that answers every search with `hits` (or an error for a
    /// query containing 「壞」) and writes down every query.
    fn mailbox(hits: usize) -> (impl Fn(String) -> Found, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let searched = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = searched.clone();
        let f = move |q: String| -> Found {
            log.lock().unwrap().push(q.clone());
            let r = if q.contains('壞') {
                Err("gmail list 500".to_string())
            } else {
                Ok(Some((0..hits).map(|i| m(&format!("o{i}"), "Shop <a@shop.invalid>", "訂單確認", "舊信", &["INBOX"])).collect()))
            };
            Box::pin(async move { r })
        };
        (f, searched)
    }

    #[tokio::test]
    async fn an_answer_without_searches_is_final() {
        let (ask, asked) = model(vec![Ok("1｜a｜b｜無".into())]);
        let (search, searched) = mailbox(1);
        let got = ask_with_lookups("題目".into(), ask, search, &tz()).await;
        assert_eq!(got, Ok("1｜a｜b｜無".to_string()));
        assert_eq!(asked.lock().unwrap().len(), 1, "one turn");
        assert!(searched.lock().unwrap().is_empty(), "nothing searched");
    }

    #[tokio::test]
    async fn kage_runs_the_searches_and_asks_once_more_only_once() {
        let (ask, asked) =
            model(vec![Ok("查｜甲\n查｜乙".into()), Ok("1｜之前買過｜不用再買｜無\n查｜丙".into())]);
        let (search, searched) = mailbox(LOOKUP_RESULTS + 2);
        let got = ask_with_lookups("題目".into(), ask, search, &tz()).await;
        assert_eq!(got, Ok("1｜之前買過｜不用再買｜無".to_string()), "the second answer, its search line dropped");
        assert_eq!(*searched.lock().unwrap(), vec!["甲".to_string(), "乙".to_string()], "丙 is never searched");
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 2, "exactly two turns");
        assert!(asked[1].starts_with("題目") && asked[1].contains("搜尋「甲」") && asked[1].contains("搜尋「乙」"));
        assert_eq!(asked[1].matches("\n   - ").count(), 2 * LOOKUP_RESULTS, "each search capped at {LOOKUP_RESULTS}");
    }

    /// 「無」 beside a search that will not be run is still 「無」, not a
    /// format error that sends the keyword digest .
    #[tokio::test]
    async fn a_second_none_beside_a_search_is_still_none() {
        let (ask, _) = model(vec![Ok("查｜甲".into()), Ok("無\n查｜上一期".into())]);
        let (search, searched) = mailbox(1);
        let got = ask_with_lookups("題目".into(), ask, search, &tz()).await;
        assert_eq!(got, Ok("無".to_string()));
        assert_eq!(parse_picks(&got.unwrap(), 3, day()), Ok(vec![]), "read as nothing worth it");
        assert_eq!(*searched.lock().unwrap(), vec!["甲".to_string()]);
    }

    #[tokio::test]
    async fn a_failed_search_is_told_and_the_model_still_answers() {
        let (ask, asked) = model(vec![Ok("查｜壞".into()), Ok("無".into())]);
        let (search, _) = mailbox(1);
        assert_eq!(ask_with_lookups("題目".into(), ask, search, &tz()).await, Ok("無".to_string()));
        assert!(asked.lock().unwrap()[1].contains("搜尋「壞」：\n   查詢失敗"));
    }

    #[tokio::test]
    async fn a_failed_turn_is_an_error_so_the_keywords_take_over() {
        let (ask, _) = model(vec![Err("quota".into())]);
        let (search, searched) = mailbox(1);
        assert!(ask_with_lookups("題目".into(), ask, search, &tz()).await.is_err());
        assert!(searched.lock().unwrap().is_empty());
        let (ask, _) = model(vec![Ok("查｜甲".into()), Err("quota".into())]);
        let (search, _) = mailbox(1);
        assert!(ask_with_lookups("題目".into(), ask, search, &tz()).await.is_err(), "the second turn failing too");
    }

    /// A light read leaves the Promotions tab to the full one — except an
    /// account-security alert filed there, which no read may skip.
    #[test]
    fn a_light_read_drops_promotions_but_never_a_security_alert() {
        let items = vec![
            m("p", "Shop <a@shop.invalid>", "訂房優惠", "", &["CATEGORY_PROMOTIONS"]),
            m("s", "Google <no-reply@accounts.google.com>", "安全性快訊", "", &["CATEGORY_PROMOTIONS"]),
            m("g", "GitHub <noreply@github.com>", "Your plan is changing", "", &["INBOX"]),
        ];
        let ids = |depth| -> Vec<String> {
            prefilter(&items, &Seen::default(), day(), depth).0.iter().map(|m| m.id.clone()).collect()
        };
        let (mut full, mut light) = (ids(Depth::Full), ids(Depth::Light));
        full.sort();
        light.sort();
        assert_eq!(full, vec!["g", "p", "s"], "the full read judges all three");
        assert_eq!(light, vec!["g", "s"], "the light read leaves only the plain promotion");
        assert!(is_held_promotion(&items[0]) && !is_held_promotion(&items[1]) && !is_held_promotion(&items[2]));
    }

    /// A light read's prompt has no word about promotions and no way to ask
    /// for old mail; the rest — what he cares about, the answer's format —
    /// is the full prompt's, line for line.
    #[test]
    fn a_light_prompt_offers_no_lookup_and_names_no_promotions() {
        let a = m("a", "GitHub <noreply@github.com>", "Your plan is changing", "starting next month", &["INBOX"]);
        let light = build_prompt(&[&a], &tz(), day(), Depth::Light);
        let full = build_prompt(&[&a], &tz(), day(), Depth::Full);
        assert!(!light.contains(&format!("{LOOKUP_TAG}｜")) && !light.contains("舊信"), "{light}");
        assert!(!light.contains("CATEGORY_PROMOTIONS") && !light.contains("促銷"), "{light}");
        assert!(light.contains("不要使用任何工具") && light.contains("編號｜為什麼重要｜要做什麼｜日期"), "{light}");
        let missing: Vec<&str> = light.lines().filter(|l| !full.lines().any(|f| f == *l)).collect();
        assert!(missing.is_empty(), "every light line is a full line: {missing:?}");
        assert!(light.len() < full.len());
    }

    /// The depth is what picks the model and the effort the CLI is started
    /// with: a light pick reaches it as sonnet at `medium`, with the same
    /// no-tool flags as the full one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_light_pick_call_runs_sonnet_medium_without_tools() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake_claude(
            d.path(),
            r#"assert args[args.index('--model')+1]=='sonnet', args
assert args[args.index('--effort')+1]=='medium', args
assert args[args.index('--tools')+1]=='', args
assert '--strict-mcp-config' in args and '--no-session-persistence' in args, args
assert sys.stdin.read()=='PROMPT 2', 'the prompt arrives on stdin'
print(json.dumps({'result':'無','is_error':False}))"#,
        );
        assert_eq!(run_pick(&bin, "main", Depth::Light, "PROMPT 2").await.unwrap(), "無");
        // The same stand-in refuses a full pick: it is not started as sonnet.
        assert!(run_pick(&bin, "main", Depth::Full, "PROMPT 2").await.is_err());
    }
}
