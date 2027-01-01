
pub mod ask;
pub mod delivery;
pub mod pick;
pub mod seen;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use regex::Regex;
use serde::Deserialize;

/// Read-only: kage never changes, labels, deletes or sends mail.
pub const SCOPE: &str = "https://www.googleapis.com/auth/gmail.readonly";
/// Credential file, relative to the data dir.
pub const DEFAULT_CREDENTIAL_FILE: &str = "gmail-oauth.json";
/// Environment override for the credential path.
pub const CREDENTIAL_ENV: &str = "KAGE_GMAIL_OAUTH";
/// Most messages looked at per fetch.
pub const MAX_MESSAGES: usize = 60;
/// Most promotions a full read fetches from the stretch the light reads
/// left ([`with_held_promotions`]) — a day of them, not one read's worth.
pub const MAX_HELD: usize = 200;
/// Most pages of one list followed — a stop for a mailbox that keeps
/// handing out pages without ids.
const MAX_PAGES: usize = 10;
/// Most lines per kind in a digest.
pub const MAX_PER_CATEGORY: usize = 8;
/// Dates further back than this are not worth mentioning.
const PAST_SLACK_DAYS: i64 = 7;
/// A year-less 「1/5」 more than this far behind today means next year.
const ROLLOVER_DAYS: i64 = 30;
/// Dates further ahead than this are noise (order numbers and the like).
const FUTURE_LIMIT_DAYS: i64 = 400;

// ───────────────────────────── credential ─────────────────────────────

/// What `scripts/gmail_auth.py` writes. Never logged.
#[derive(Debug, Clone, Deserialize)]
pub struct OAuthCredential {
    /// OAuth client (「桌面應用程式」) id.
    pub client_id: String,
    /// That client's secret.
    pub client_secret: String,
    /// The long-lived grant from the one-time consent.
    pub refresh_token: String,
    /// Token endpoint.
    #[serde(default = "default_token_uri")]
    pub token_uri: String,
}

fn default_token_uri() -> String {
    "https://oauth2.googleapis.com/token".to_string()
}

/// `KAGE_GMAIL_OAUTH` when set, else `<data_dir>/gmail-oauth.json`.
pub fn credential_path(data_dir: &Path) -> PathBuf {
    credential_path_from(data_dir, std::env::var(CREDENTIAL_ENV).ok().as_deref())
}

/// [`credential_path`] with the override injected (testable).
pub fn credential_path_from(data_dir: &Path, override_: Option<&str>) -> PathBuf {
    match override_.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => data_dir.join(DEFAULT_CREDENTIAL_FILE),
    }
}

/// `Ok(None)` = not granted → mail is off. A file that exists but is broken
/// is an error, so a half-done grant is noticed instead of silently off.
pub fn load_credential(path: &Path) -> Result<Option<OAuthCredential>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let c: OAuthCredential = serde_json::from_str(&raw)
        .map_err(|e| format!("{}: not a Gmail OAuth credential: {e}", path.display()))?;
    if c.client_id.trim().is_empty() || c.client_secret.trim().is_empty() || c.refresh_token.trim().is_empty() {
        return Err(format!("{}: client_id / client_secret / refresh_token missing", path.display()));
    }
    Ok(Some(c))
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Form body that trades the refresh token for an access token.
pub fn refresh_body(c: &OAuthCredential) -> String {
    format!(
        "grant_type=refresh_token&client_id={}&client_secret={}&refresh_token={}",
        urlencode(&c.client_id),
        urlencode(&c.client_secret),
        urlencode(&c.refresh_token)
    )
}

/// Gmail search for everything received after `since` (Gmail accepts epoch
/// seconds in `after:`). Chats are not mail.
pub fn list_query(since: DateTime<Utc>) -> String {
    format!("after:{} -in:chats", since.timestamp())
}

// ───────────────────────────── parsing ─────────────────────────────

/// One message as kage keeps it: headers and Gmail's snippet, never the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailItem {
    /// Gmail message id.
    pub id: String,
    /// `From` header as sent.
    pub from: String,
    /// `Subject` header.
    pub subject: String,
    /// Gmail's preview text, entities decoded.
    pub snippet: String,
    /// When Gmail received it (epoch ms).
    pub received_ms: i64,
    /// Gmail label ids (INBOX, CATEGORY_PROMOTIONS, …).
    pub labels: Vec<String>,
}

/// `users.messages.list` → message ids.
pub fn parse_list(raw: &str) -> Result<Vec<String>, String> {
    let v: serde_json::Value = serde_json::from_str(raw).map_err(|e| format!("list json: {e}"))?;
    Ok(v.get("messages")
        .and_then(|m| m.as_array())
        .map(|a| a.iter().filter_map(|m| m.get("id")?.as_str().map(String::from)).collect())
        .unwrap_or_default())
}

/// `users.messages.get?format=metadata` → [`MailItem`].
/// The token of the page after this one, when `users.messages.list` says
/// there is one.
pub fn next_page(raw: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    v.get("nextPageToken")?.as_str().filter(|t| !t.is_empty()).map(str::to_string)
}

pub fn parse_message(raw: &str) -> Result<MailItem, String> {
    let v: serde_json::Value = serde_json::from_str(raw).map_err(|e| format!("message json: {e}"))?;
    let id = v.get("id").and_then(|x| x.as_str()).ok_or("message has no id")?.to_string();
    let header = |name: &str| -> String {
        v.pointer("/payload/headers")
            .and_then(|h| h.as_array())
            .and_then(|h| {
                h.iter().find(|x| {
                    x.get("name").and_then(|n| n.as_str()).is_some_and(|n| n.eq_ignore_ascii_case(name))
                })
            })
            .and_then(|x| x.get("value")?.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let labels = v
        .get("labelIds")
        .and_then(|l| l.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let received_ms = v
        .get("internalDate")
        .and_then(|d| d.as_str().and_then(|s| s.parse().ok()).or_else(|| d.as_i64()))
        .unwrap_or(0);
    Ok(MailItem {
        id,
        from: header("From"),
        subject: header("Subject"),
        snippet: decode_entities(v.get("snippet").and_then(|s| s.as_str()).unwrap_or("")),
        received_ms,
        labels,
    })
}

/// Gmail snippets arrive HTML-escaped.
fn decode_entities(s: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"&(#x[0-9a-fA-F]+|#[0-9]+|amp|lt|gt|quot|apos|nbsp);").unwrap());
    re.replace_all(s, |c: &regex::Captures| {
        let e = &c[1];
        let ch = match e {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ if e.starts_with("#x") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
            _ => e[1..].parse::<u32>().ok().and_then(char::from_u32),
        };
        ch.map(String::from).unwrap_or_else(|| c[0].to_string())
    })
    .into_owned()
}

/// 「電力公司 <e@power.example.invalid>」→「電力公司」; a bare address stays as it is.
pub fn sender_name(from: &str) -> &str {
    let name = match from.find('<') {
        Some(i) if i > 0 => from[..i].trim(),
        _ => from.trim(),
    };
    let name = name.trim_matches('"').trim();
    if name.is_empty() { from.trim() } else { name }
}

// ───────────────────────────── triage ─────────────────────────────

/// The kinds of mail worth telling the owner about. Order = digest order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// Sign-in alerts, password changes.
    Security,
    /// Bills, payment notices.
    Bill,
    /// School / kindergarten / childcare.
    School,
    /// Hospitals, clinics, appointments.
    Medical,
    /// Hotels, flights, reservations.
    Booking,
}

impl Category {
    /// Every kind, in digest order.
    pub const ALL: [Category; 5] =
        [Category::Security, Category::Bill, Category::School, Category::Medical, Category::Booking];

    /// Heading shown in the digest.
    pub fn label(self) -> &'static str {
        match self {
            Category::Security => "🔐 帳號安全",
            Category::Bill => "💳 帳單",
            Category::School => "🏫 學校",
            Category::Medical => "🏥 醫療",
            Category::Booking => "🧳 訂房／行程",
        }
    }

    /// The suggested next step, fixed per kind (no model needed for this).
    pub fn action(self) -> &'static str {
        match self {
            Category::Security => "確認是不是你本人；不是就馬上改密碼",
            Category::Bill => "核對金額和繳費期限",
            Category::School => "看要不要回覆或準備東西",
            Category::Medical => "確認時間；有日期就加日曆",
            Category::Booking => "核對日期和預約號；有日期就加日曆",
        }
    }

    fn keywords(self) -> &'static [&'static str] {
        match self {
            Category::Security => &[
                "安全性快訊", "security alert", "新的登入", "新裝置", "登入你的", "登入您的",
                "異常登入", "可疑", "密碼已變更", "password changed", "new sign-in", "sign-in attempt",
            ],
            Category::Bill => &[
                "帳單", "繳費", "繳款", "扣款", "應繳", "付款通知", "invoice", "statement", "payment due",
            ],
            Category::School => &["學校", "幼兒園", "托嬰", "托育", "家長", "國小", "school"],
            Category::Medical => &[
                "醫院", "診所", "門診", "掛號", "看診", "回診", "健保", "疫苗", "hospital", "clinic",
            ],
            Category::Booking => &[
                "訂房", "訂位", "預訂", "入住", "機票", "航班", "訂單確認", "booking", "reservation",
                "itinerary",
            ],
        }
    }
}

/// Which kind a message is, if any. Checked in a fixed order so a hospital's
/// bill is medical and a phishing-looking "promotion" still counts as security.
pub fn classify(m: &MailItem) -> Option<Category> {
    if pick::is_calendar_notice(m) {
        return None;
    }
    let hay = format!("{}\n{}\n{}", m.from, m.subject, m.snippet).to_lowercase();
    let has = |c: Category| c.keywords().iter().any(|k| hay.contains(k));
    if has(Category::Security) {
        return Some(Category::Security);
    }
    if m.labels.iter().any(|l| l == "CATEGORY_PROMOTIONS" || l == "CATEGORY_SOCIAL") {
        return None;
    }
    [Category::Medical, Category::School, Category::Bill, Category::Booking]
        .into_iter()
        .find(|c| has(*c))
}

// ───────────────────────────── dates ─────────────────────────────

pub fn extract_dates(text: &str, today: NaiveDate) -> Vec<NaiveDate> {
    static FULL: OnceLock<Regex> = OnceLock::new();
    static CJK: OnceLock<Regex> = OnceLock::new();
    static SLASH: OnceLock<Regex> = OnceLock::new();
    let full = FULL.get_or_init(|| {
        Regex::new(r"(?:^|[^\d])(\d{4})(?:[/\-.](\d{1,2})[/\-.](\d{1,2})|年(\d{1,2})月(\d{1,2})日?)(?:[^\d]|$)").unwrap()
    });
    let cjk = CJK.get_or_init(|| Regex::new(r"(?:^|[^\d年])(\d{1,2})月(\d{1,2})[日號]").unwrap());
    let slash = SLASH.get_or_init(|| Regex::new(r"(?:^|[^\d./\-])(\d{1,2})/(\d{1,2})(?:[^\d/]|$)").unwrap());

    let mut out = Vec::new();
    for c in full.captures_iter(text) {
        let y: i32 = c[1].parse().unwrap_or(0);
        let (m, d) = match (c.get(2), c.get(3), c.get(4), c.get(5)) {
            (Some(m), Some(d), _, _) | (_, _, Some(m), Some(d)) => (m.as_str(), d.as_str()),
            _ => continue,
        };
        if let (Ok(m), Ok(d)) = (m.parse(), d.parse()) {
            if let Some(date) = NaiveDate::from_ymd_opt(y, m, d) {
                out.push(date);
            }
        }
    }
    let yearless = cjk.captures_iter(text).chain(slash.captures_iter(text));
    for c in yearless {
        let (Ok(m), Ok(d)) = (c[1].parse::<u32>(), c[2].parse::<u32>()) else { continue };
        let Some(mut date) = NaiveDate::from_ymd_opt(today.year(), m, d) else { continue };
        if (today - date).num_days() > ROLLOVER_DAYS {
            match NaiveDate::from_ymd_opt(today.year() + 1, m, d) {
                Some(next) => date = next,
                None => continue,
            }
        }
        out.push(date);
    }
    out.retain(|d| {
        let delta = (*d - today).num_days();
        (-PAST_SLACK_DAYS..=FUTURE_LIMIT_DAYS).contains(&delta)
    });
    out.sort();
    out.dedup();
    out
}

// ───────────────────────────── digest ─────────────────────────────

/// What a fetch boils down to.
#[derive(Debug, Clone)]
pub struct Digest {
    /// Plain text for Telegram (no tables, no markdown).
    pub text: String,
    /// Messages that made it in.
    pub picked: usize,
    pub dated: Vec<(String, NaiveDate)>,
}

/// Most model picks listed by name; the rest are counted, so the message
/// stays well under Telegram's 4096 characters (review of the pick PR:
/// 12 × sender + 40-char subject + 60 + 60 ≈ 2,400 at most).
pub const MAX_PICKS_LISTED: usize = 12;

/// Most routine kinds named on the closing line; the rest are counted.
const MAX_ROUTINE_NAMED: usize = 3;

pub fn digest(items: &[MailItem], today: NaiveDate, seen: &seen::Seen) -> Option<Digest> {
    digest_and_shown(items, today, seen).0
}

pub fn digest_and_shown(items: &[MailItem], today: NaiveDate, seen: &seen::Seen) -> (Option<Digest>, Vec<String>) {
    let mut picked: Vec<(Category, &MailItem)> =
        items.iter().filter_map(|m| classify(m).map(|c| (c, m))).collect();
    picked.sort_by_key(|(_, m)| std::cmp::Reverse(m.received_ms));
    let (routine, picked): (Vec<_>, Vec<_>) =
        picked.into_iter().partition(|(c, m)| seen::is_routine(m, *c, seen, today));
    let mut shown: Vec<String> = routine.iter().map(|(_, m)| seen::kind_id(m)).collect();
    if picked.is_empty() {
        return (None, shown);
    }
    let mut text = format!("📬 信箱：挑出 {} 封要處理的\n", picked.len());
    for cat in Category::ALL {
        let mine: Vec<&MailItem> = picked.iter().filter(|(c, _)| *c == cat).map(|(_, m)| *m).collect();
        if mine.is_empty() {
            continue;
        }
        text.push_str(&format!("\n{}（{} 封）→ {}\n", cat.label(), mine.len(), cat.action()));
        for m in mine.iter().take(MAX_PER_CATEGORY) {
            let subject = if m.subject.is_empty() { "（無主旨）" } else { m.subject.as_str() };
            let dates = extract_dates(&format!("{}\n{}", m.subject, m.snippet), today);
            let mut line = format!("・{}｜{}", sender_name(&m.from), subject);
            if !dates.is_empty() {
                let shown: Vec<String> = dates.iter().map(|d| d.format("%m/%d").to_string()).collect();
                line.push_str(&format!("（提到 {}）", shown.join("、")));
            }
            text.push_str(&line);
            text.push('\n');
            shown.push(seen::kind_id(m));
        }
        if mine.len() > MAX_PER_CATEGORY {
            text.push_str(&format!("・…另 {} 封\n", mine.len() - MAX_PER_CATEGORY));
        }
    }
    if !routine.is_empty() {
        text.push_str(&routine_line(&routine, seen, today));
    }
    (Some(Digest { text: text.trim_end().to_string(), picked: picked.len(), dated: Vec::new() }), shown)
}

pub fn digest_from_picks(
    cands: &[&MailItem],
    picks: &[pick::Pick],
    routine: &[&MailItem],
    today: NaiveDate,
    seen: &seen::Seen,
) -> (Option<Digest>, Vec<String>, Vec<pick::PickedRecord>) {
    let mut shown: Vec<String> = routine.iter().map(|m| seen::kind_id(m)).collect();
    let chosen: Vec<(&MailItem, &pick::Pick)> =
        picks.iter().filter_map(|p| cands.get(p.index).map(|m| (*m, p))).collect();
    if chosen.is_empty() {
        return (None, shown, Vec::new());
    }
    let mut text = format!("📬 信箱：{} 封值得看\n", chosen.len());
    // Past the cap: counted only, not shown, no dates, not recorded.
    let over = chosen.len().saturating_sub(MAX_PICKS_LISTED);
    let total = chosen.len();
    let chosen = &chosen[..total - over];
    let mut dated = Vec::new();
    let mut records = Vec::new();
    for (m, p) in chosen {
        let subject = if m.subject.trim().is_empty() { "（無主旨）".to_string() } else { delivery::trim_title(&m.subject) };
        let due = p.due;
        let mut line = format!("\n・{}｜{} → {}／{}", sender_name(&m.from), subject, p.reason, p.action);
        if let Some(d) = due {
            line.push_str(&format!("（{} 要處理）", d.format("%m/%d")));
            dated.push((m.id.clone(), d));
        }
        text.push_str(&line);
        shown.push(seen::kind_id(m));
        records.push(pick::PickedRecord {
            from: m.from.clone(),
            subject: m.subject.clone(),
            reason: p.reason.clone(),
            action: p.action.clone(),
            source: "model".into(),
            due,
            id: m.id.clone(),
        });
    }
    if over > 0 {
        text.push_str(&format!("\n・…另 {over} 封挑中沒列"));
    }
    let rest = cands.len().saturating_sub(total);
    if rest > 0 {
        text.push_str(&format!("\n\n其餘 {rest} 封沒列"));
    }
    if !routine.is_empty() {
        let r: Vec<(Category, &MailItem)> = routine.iter().map(|m| (Category::Booking, *m)).collect();
        text.push_str(&routine_line(&r, seen, today));
    }
    (Some(Digest { text, picked: total, dated }), shown, records)
}

/// 「🔁 例行信 N 封沒列：寄件者｜主旨（最近 7 天第 K 天）」, one entry per kind
/// (newest mail's subject), at most [`MAX_ROUTINE_NAMED`] named.
fn routine_line(routine: &[(Category, &MailItem)], seen: &seen::Seen, today: NaiveDate) -> String {
    let mut kinds: Vec<(String, &MailItem)> = Vec::new();
    for (_, m) in routine {
        let id = seen::kind_id(m);
        if !kinds.iter().any(|(k, _)| *k == id) {
            kinds.push((id, *m));
        }
    }
    let named: Vec<String> = kinds
        .iter()
        .take(MAX_ROUTINE_NAMED)
        .map(|(id, m)| {
            let subject = if m.subject.trim().is_empty() { "（無主旨）".to_string() } else { delivery::trim_title(&m.subject) };
            let k = seen.days_before(id, today) + 1;
            format!("{}｜{}（最近 {} 天第 {} 天）", sender_name(&m.from), subject, seen::WINDOW_DAYS, k)
        })
        .collect();
    let mut line = format!("\n🔁 例行信 {} 封沒列：{}", routine.len(), named.join("；"));
    if kinds.len() > MAX_ROUTINE_NAMED {
        line.push_str(&format!("…等 {} 種", kinds.len()));
    }
    line
}

// ───────────────────────────── Gmail calls ─────────────────────────────

fn http() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::http::client_builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| crate::http::client())
    })
}

async fn get_text(req: reqwest::RequestBuilder, what: &str) -> Result<String, String> {
    let resp = req.send().await.map_err(|e| format!("{what} request: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| format!("{what} body: {e}"))?;
    if !status.is_success() {
        // Error bodies from Google carry no secrets; the token never appears.
        return Err(format!("{what} {status}: {}", text.chars().take(200).collect::<String>()));
    }
    Ok(text)
}

/// Refresh token → access token.
pub async fn access_token(c: &OAuthCredential) -> Result<String, String> {
    let req = http()
        .post(&c.token_uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(refresh_body(c));
    let text = get_text(req, "gmail token").await?;
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("gmail token json: {e}"))?;
    v.get("access_token")
        .and_then(|t| t.as_str())
        .map(String::from)
        .ok_or_else(|| "gmail token response has no access_token".to_string())
}

const API: &str = "https://gmail.googleapis.com/gmail/v1/users/me/messages";

/// Messages received after `since`, newest first, headers and snippet only.
/// `Ok(None)` = not granted (mail is off).
pub async fn fetch_recent(data_dir: &Path, since: DateTime<Utc>) -> Result<Option<Vec<MailItem>>, String> {
    fetch_list(data_dir, list_query(since), MAX_MESSAGES).await
}

/// Read the complete sweep window before the caller advances its watermark.
/// The query overlaps its boundary seconds; the caller filters timestamps
/// at millisecond precision before admitting evidence.
pub(crate) async fn fetch_proactive_changes(
    data_dir: &Path,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Option<Vec<MailItem>>, String> {
    let q = format!("{} before:{}", list_query(since - chrono::TimeDelta::seconds(1)), until.timestamp() + 1);
    fetch_list(data_dir, q, usize::MAX).await
}


/// A read with the promotions the light reads before it left behind (see
/// [`pick::Depth`]): `fetched` — the fresh read, everything after `until` —
/// plus the Promotions tab between `from` and `until`, headers and snippet
/// only like the rest. Only what a light read really skipped is added
/// ([`pick::is_held_promotion`]), each mail once. `from` not before `until`
/// → nothing was held and Gmail is not asked; a read that failed or is off
/// stays as it is. A failed second fetch fails the read, so the same
/// promotions are still ahead of the next full one. At most [`MAX_HELD`],
/// newest first; reaching that is logged, since older ones were left out.
pub async fn with_held_promotions(
    data_dir: &Path,
    fetched: Result<Option<Vec<MailItem>>, String>,
    from: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Option<Vec<MailItem>>, String> {
    let mut items = match fetched {
        Ok(Some(items)) => items,
        other => return other,
    };
    if from >= until {
        return Ok(Some(items));
    }
    let held = fetch_list(data_dir, held_query(from, until), MAX_HELD).await?.unwrap_or_default();
    if held.len() >= MAX_HELD {
        tracing::warn!(target: "kage::mail", cap = MAX_HELD, "held promotions reached the cap; older ones were not fetched");
    }
    for m in held {
        if pick::is_held_promotion(&m) && !items.iter().any(|have| have.id == m.id) {
            items.push(m);
        }
    }
    Ok(Some(items))
}

/// Gmail search for the Promotions tab received after `from` and before
/// `until` (epoch seconds, as in [`list_query`]). Chats are not mail.
pub fn held_query(from: DateTime<Utc>, until: DateTime<Utc>) -> String {
    format!("category:promotions after:{} before:{} -in:chats", from.timestamp(), until.timestamp())
}

pub async fn search(
    data_dir: &Path,
    query: String,
    before: DateTime<Utc>,
    more: usize,
) -> Result<Option<Vec<MailItem>>, String> {
    fetch_list(data_dir, search_query(&query, before), pick::LOOKUP_RESULTS + more).await
}

/// The model's words as a Gmail search: one line, only mail received before
/// `before` (epoch seconds, as in [`list_query`]), chats left out.
pub fn search_query(q: &str, before: DateTime<Utc>) -> String {
    format!("{} before:{} -in:chats", q.split_whitespace().collect::<Vec<_>>().join(" "), before.timestamp())
}

/// Whether this instance has been granted a mailbox at all (the credential
/// file is there). Says nothing about whether the grant still works.
pub fn granted(data_dir: &Path) -> bool {
    endpoint(data_dir).0.is_file()
}

/// Mail a live turn asked kage to find ([`ask`]): Gmail's own search over the
/// whole mailbox, at most `max`, newest first, headers and snippet only.
/// `Ok(None)` = not granted.
pub async fn find(data_dir: &Path, query: &str, max: usize) -> Result<Option<Vec<MailItem>>, String> {
    fetch_list(data_dir, find_query(query), max).await
}

/// The words as a Gmail search: one line, chats left out.
pub fn find_query(q: &str) -> String {
    format!("{} -in:chats", q.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// One message with its text — the only shape that carries a body, made
/// only by [`read_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailText {
    /// Headers and snippet, as everywhere else.
    pub item: MailItem,
    /// The message as plain text ([`body_text`]).
    pub text: String,
}

/// One message in full, for a live turn that asked for it ([`ask`]) — the
/// only call that fetches a body. `Ok(None)` = not granted.
pub async fn read_text(data_dir: &Path, id: &str) -> Result<Option<MailText>, String> {
    let (credential, api) = endpoint(data_dir);
    let Some(cred) = load_credential(&credential)? else { return Ok(None) };
    let token = access_token(&cred).await?;
    let url = reqwest::Url::parse_with_params(&format!("{api}/{}", urlencode(id)), &[("format", "full")])
        .map_err(|e| format!("gmail read url: {e}"))?;
    let raw = get_text(http().get(url).bearer_auth(&token), "gmail read").await?;
    Ok(Some(MailText { item: parse_message(&raw)?, text: body_text(&raw)? }))
}

/// A `format=full` message as plain text: its first `text/plain` part, else
/// its first `text/html` part with the markup taken out ([`html_to_text`]).
/// Attachments are never read. Bytes that are not UTF-8 come out as
/// replacement characters. No readable part → an empty string.
pub fn body_text(raw: &str) -> Result<String, String> {
    use base64::Engine;
    let v: serde_json::Value = serde_json::from_str(raw).map_err(|e| format!("message json: {e}"))?;
    fn first<'a>(part: &'a serde_json::Value, mime: &str) -> Option<&'a str> {
        if part.get("filename").and_then(|f| f.as_str()).is_some_and(|f| !f.is_empty()) {
            // An attachment, and everything inside it (a forwarded message's
            // own parts): never the text.
            return None;
        }
        if part.get("mimeType").and_then(|m| m.as_str()).is_some_and(|m| m.eq_ignore_ascii_case(mime)) {
            if let Some(data) = part.pointer("/body/data").and_then(|d| d.as_str()).filter(|d| !d.is_empty()) {
                return Some(data);
            }
        }
        part.get("parts")?.as_array()?.iter().find_map(|p| first(p, mime))
    }
    let Some(payload) = v.get("payload") else { return Ok(String::new()) };
    let decode = |data: &str| -> Result<String, String> {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(data.trim_end_matches('='))
            .map_err(|e| format!("message body: {e}"))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    if let Some(data) = first(payload, "text/plain") {
        return Ok(decode(data)?.replace("\r\n", "\n").trim().to_string());
    }
    match first(payload, "text/html") {
        Some(data) => Ok(html_to_text(&decode(data)?)),
        None => Ok(String::new()),
    }
}

/// HTML mail as readable text: scripts, styles and comments dropped, block
/// ends turned into line breaks, every other tag removed, entities decoded,
/// runs of blank space closed up.
pub fn html_to_text(html: &str) -> String {
    static DROP: OnceLock<Regex> = OnceLock::new();
    static BREAK: OnceLock<Regex> = OnceLock::new();
    static TAG: OnceLock<Regex> = OnceLock::new();
    let drop = DROP.get_or_init(|| Regex::new(r"(?is)<script\b.*?</script\s*>|<style\b.*?</style\s*>|<head\b.*?</head\s*>|<!--.*?-->").unwrap());
    let brk = BREAK.get_or_init(|| Regex::new(r"(?i)<br\s*/?>|</(p|div|tr|li|h[1-6]|table|blockquote)\s*>").unwrap());
    let tag = TAG.get_or_init(|| Regex::new(r"(?s)<[^>]*>").unwrap());
    let s = drop.replace_all(html, " ");
    let s = brk.replace_all(&s, "\n");
    let s = decode_entities(&tag.replace_all(&s, ""));
    let mut out: Vec<String> = Vec::new();
    for line in s.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() && out.last().is_none_or(|l| l.is_empty()) {
            continue;
        }
        out.push(line);
    }
    out.join("\n").trim().to_string()
}

/// `users.messages.list` for `q` (at most `max`, newest first) — following
/// Gmail's pages until there are `max` ids or no page is left, since a page
/// may be shorter than asked for — then each message's headers and snippet
/// (`format=metadata`), never a body.
async fn fetch_list(data_dir: &Path, q: String, max: usize) -> Result<Option<Vec<MailItem>>, String> {
    let (credential, api) = endpoint(data_dir);
    let Some(cred) = load_credential(&credential)? else { return Ok(None) };
    let token = access_token(&cred).await?;
    let mut ids: Vec<String> = Vec::new();
    let mut page: Option<String> = None;
    let all_pages = max == usize::MAX;
    let page_limit = if all_pages { usize::MAX } else { MAX_PAGES };
    let mut tokens = std::collections::HashSet::new();
    for _ in 0..page_limit {
        let mut params = {
            let max = max.min(500);
            vec![("q", q.clone()), ("maxResults", max.to_string())]
        };
        if let Some(p) = page.take() {
            params.push(("pageToken", p));
        }
        let url = reqwest::Url::parse_with_params(&api, &params).map_err(|e| format!("gmail list url: {e}"))?;
        let raw = get_text(http().get(url).bearer_auth(&token), "gmail list").await?;
        ids.extend(parse_list(&raw)?);
        page = next_page(&raw);
        if all_pages && page.as_ref().is_some_and(|token| !tokens.insert(token.clone())) {
            return Err("gmail list repeated a page token".into());
        }
        if page.is_none() || ids.len() >= max {
            break;
        }
    }
    ids.truncate(max);
    let mut items = Vec::with_capacity(ids.len());
    for id in ids {
        let url = reqwest::Url::parse_with_params(
            &format!("{api}/{}", urlencode(&id)),
            &[
                ("format", "metadata"),
                ("metadataHeaders", "From"),
                ("metadataHeaders", "Subject"),
            ],
        )
        .map_err(|e| format!("gmail get url: {e}"))?;
        items.push(parse_message(&get_text(http().get(url).bearer_auth(&token), "gmail get").await?)?);
    }
    Ok(Some(items))
}

/// Where the Gmail calls go: the credential file and the messages endpoint.
fn endpoint(data_dir: &Path) -> (PathBuf, String) {
    #[cfg(test)]
    if let Some(at) = test_endpoint::get() {
        return at;
    }
    (credential_path(data_dir), API.to_string())
}

/// Tests point the current thread's Gmail calls at a local stand-in, so a
/// whole read can be driven end to end without the network or a real grant.
#[cfg(test)]
pub(crate) mod test_endpoint {
    use std::cell::RefCell;
    use std::path::PathBuf;

    thread_local! {
        static AT: RefCell<Option<(PathBuf, String)>> = const { RefCell::new(None) };
    }

    /// Back to the real endpoint when dropped.
    pub(crate) struct Reset;

    impl Drop for Reset {
        fn drop(&mut self) {
            AT.with(|a| *a.borrow_mut() = None);
        }
    }

    pub(crate) fn set(credential: PathBuf, api: String) -> Reset {
        AT.with(|a| *a.borrow_mut() = Some((credential, api)));
        Reset
    }

    pub(super) fn get() -> Option<(PathBuf, String)> {
        AT.with(|a| a.borrow().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[tokio::test]
    async fn outbound_tls_offers_hybrid_first_and_classic_fallback() {
        use tokio::net::TcpListener;
        use tokio_rustls::{LazyConfigAcceptor, rustls::NamedGroup};

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let read_hello = async {
            let (socket, _) = listener.accept().await.unwrap();
            let hello = LazyConfigAcceptor::new(Default::default(), socket).await.unwrap();
            hello.client_hello().named_groups().unwrap().to_vec()
        };
        let groups = tokio::select! {
            groups = read_hello => groups,
            result = http().get(url).send() => panic!("request ended before ClientHello: {result:?}"),
        };
        assert_eq!(groups.first(), Some(&NamedGroup::X25519MLKEM768), "{groups:?}");
        assert!(groups.contains(&NamedGroup::X25519), "{groups:?}");
    }

    fn tw(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn msg(from: &str, subject: &str, snippet: &str, labels: &[&str]) -> MailItem {
        MailItem {
            id: "m1".into(),
            from: from.into(),
            subject: subject.into(),
            snippet: snippet.into(),
            received_ms: 1_761_350_400_000,
            labels: labels.iter().map(|s| s.to_string()).collect(),
        }
    }

    // ── credential ──
    #[test]
    fn missing_credential_file_means_disabled_not_error() {
        let dir = tempfile::tempdir().unwrap();
        let got = load_credential(&dir.path().join("gmail-oauth.json")).unwrap();
        assert!(got.is_none());
    }

    #[test]
    fn credential_with_empty_refresh_token_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gmail-oauth.json");
        std::fs::write(&p, r#"{"client_id":"a","client_secret":"b","refresh_token":" "}"#).unwrap();
        assert!(load_credential(&p).is_err());
    }

    #[test]
    fn credential_loads_and_defaults_token_uri() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gmail-oauth.json");
        std::fs::write(&p, r#"{"client_id":"a","client_secret":"b","refresh_token":"r"}"#).unwrap();
        let c = load_credential(&p).unwrap().unwrap();
        assert_eq!(c.refresh_token, "r");
        assert_eq!(c.token_uri, "https://oauth2.googleapis.com/token");
    }

    #[test]
    fn credential_path_honours_override() {
        let d = Path::new("/data");
        assert_eq!(credential_path_from(d, None), PathBuf::from("/data/gmail-oauth.json"));
        assert_eq!(credential_path_from(d, Some(" ")), PathBuf::from("/data/gmail-oauth.json"));
        assert_eq!(credential_path_from(d, Some("/k/x.json")), PathBuf::from("/k/x.json"));
    }

    #[test]
    fn refresh_body_is_refresh_grant_and_encoded() {
        let c = OAuthCredential {
            client_id: "id 1".into(),
            client_secret: "s&2".into(),
            refresh_token: "1//r=".into(),
            token_uri: default_token_uri(),
        };
        let b = refresh_body(&c);
        assert!(b.starts_with("grant_type=refresh_token&"), "{b}");
        assert!(b.contains("client_id=id%201"), "{b}");
        assert!(b.contains("client_secret=s%262"), "{b}");
        assert!(b.contains("refresh_token=1%2F%2Fr%3D"), "{b}");
    }

    #[test]
    fn scope_is_read_only() {
        assert_eq!(SCOPE, "https://www.googleapis.com/auth/gmail.readonly");
    }

    #[test]
    fn list_query_is_after_epoch_seconds() {
        let since = Utc.with_ymd_and_hms(2026, 10, 24, 0, 0, 0).unwrap();
        assert_eq!(list_query(since), format!("after:{} -in:chats", since.timestamp()));
    }

    // ── parsing ──
    #[test]
    fn parses_list_ids() {
        let ids = parse_list(r#"{"messages":[{"id":"a","threadId":"t"},{"id":"b","threadId":"t"}],"resultSizeEstimate":2}"#).unwrap();
        assert_eq!(ids, vec!["a", "b"]);
        assert!(parse_list(r#"{"resultSizeEstimate":0}"#).unwrap().is_empty());
    }

    #[test]
    fn parses_metadata_message() {
        let raw = r#"{"id":"x1","labelIds":["INBOX","CATEGORY_UPDATES"],
          "snippet":"您的帳單 &amp; 明細 &#39;10 月&#39;","internalDate":"1761350400000",
          "payload":{"headers":[{"name":"From","value":"電力公司 <e@power.example.invalid>"},
                                {"name":"subject","value":"電費帳單"}]}}"#;
        let m = parse_message(raw).unwrap();
        assert_eq!(m.id, "x1");
        assert_eq!(m.from, "電力公司 <e@power.example.invalid>");
        assert_eq!(m.subject, "電費帳單");
        assert_eq!(m.snippet, "您的帳單 & 明細 '10 月'");
        assert_eq!(m.received_ms, 1_761_350_400_000);
        assert!(m.labels.contains(&"CATEGORY_UPDATES".to_string()));
    }

    // ── triage ──
    #[test]
    fn security_alert_is_security() {
        let m = msg("Google <no-reply@accounts.google.com>", "安全性快訊", "有新裝置登入你的帳戶", &["INBOX"]);
        assert_eq!(classify(&m), Some(Category::Security));
        let m = msg("x", "Security alert", "New sign-in on Windows", &["INBOX"]);
        assert_eq!(classify(&m), Some(Category::Security));
    }

    #[test]
    fn bill_school_medical_booking() {
        assert_eq!(classify(&msg("電力公司", "電子帳單通知", "本期應繳", &["INBOX"])), Some(Category::Bill));
        assert_eq!(classify(&msg("幼兒園", "家長通知", "", &["INBOX"])), Some(Category::School));
        assert_eq!(classify(&msg("範例醫院", "門診預約提醒", "", &["INBOX"])), Some(Category::Medical));
        assert_eq!(classify(&msg("Agoda", "訂房確認 #123", "入住 10/27", &["INBOX"])), Some(Category::Booking));
    }

    #[test]
    fn promotions_are_dropped_even_with_keywords() {
        let m = msg("Agoda", "訂房優惠 5 折", "限時", &["INBOX", "CATEGORY_PROMOTIONS"]);
        assert_eq!(classify(&m), None);
    }

    #[test]
    fn security_survives_promotions_label() {
        let m = msg("Google", "安全性快訊", "新裝置登入", &["CATEGORY_PROMOTIONS"]);
        assert_eq!(classify(&m), Some(Category::Security));
    }

    #[test]
    fn ordinary_mail_is_dropped() {
        assert_eq!(classify(&msg("朋友", "週末吃飯", "要不要", &["INBOX"])), None);
    }

    #[test]
    fn every_category_has_label_and_action() {
        for c in Category::ALL {
            assert!(!c.label().is_empty());
            assert!(!c.action().is_empty());
        }
    }

    // ── dates ──
    #[test]
    fn extracts_dates_in_common_forms() {
        let today = tw(2026, 10, 25);
        let got = extract_dates("繳費期限 2026/11/05，門診 11月12日，入住 10/27，另 2026-12-01", today);
        assert_eq!(got, vec![tw(2026, 10, 27), tw(2026, 11, 5), tw(2026, 11, 12), tw(2026, 12, 1)]);
    }

    #[test]
    fn month_day_without_year_rolls_to_next_year_when_long_past() {
        let today = tw(2026, 12, 20);
        assert_eq!(extract_dates("1/5 回診", today), vec![tw(2027, 1, 5)]);
    }

    #[test]
    fn rejects_non_dates_and_fractions() {
        let today = tw(2026, 10, 25);
        assert!(extract_dates("比例 13/45、版本 1.2/3、金額 2,350", today).is_empty());
        assert!(extract_dates("訂單 20301231123", today).is_empty());
    }

    #[test]
    fn drops_dates_far_in_past() {
        let today = tw(2026, 10, 25);
        assert!(extract_dates("2025/01/01 的帳單", today).is_empty());
    }

    // ── digest ──
    #[test]
    fn digest_none_when_nothing_matters() {
        let items = vec![msg("朋友", "吃飯", "", &["INBOX"])];
        assert!(digest(&items, tw(2026, 10, 25), &seen::Seen::default()).is_none());
    }

    #[test]
    fn digest_groups_by_category_security_first_with_action_and_dates() {
        let items = vec![
            msg("電力公司 <e@t>", "電子帳單", "繳費期限 11/05", &["INBOX"]),
            msg("Google <g@g>", "安全性快訊", "新裝置登入", &["INBOX"]),
            msg("朋友", "吃飯", "", &["INBOX"]),
        ];
        let d = digest(&items, tw(2026, 10, 25), &seen::Seen::default()).unwrap();
        let sec = d.text.find(Category::Security.label()).unwrap();
        let bill = d.text.find(Category::Bill.label()).unwrap();
        assert!(sec < bill, "{}", d.text);
        assert!(d.text.contains("電子帳單"));
        assert!(!d.text.contains("吃飯"));
        assert!(d.text.contains(Category::Bill.action()));
        assert!(d.text.contains("11/05"), "{}", d.text);
        assert_eq!(d.picked, 2);
        // Shown on the line, never proposed: nobody judged what 11/05 is.
        assert!(d.text.contains("（提到 11/05）"), "{}", d.text);
        assert!(d.dated.is_empty(), "the keyword digest proposes no dates: {:?}", d.dated);
    }

    fn mail_id(id: &str, from: &str, subject: &str, snippet: &str) -> MailItem {
        let mut m = msg(from, subject, snippet, &["INBOX"]);
        m.id = id.into();
        m
    }
    /// Seen on the two days before `today`.
    fn seen_twice(ms: &[&MailItem], today: NaiveDate) -> seen::Seen {
        let mut s = seen::Seen::default();
        for m in ms {
            s.mark(&seen::kind_id(m), today - chrono::Duration::days(1));
            s.mark(&seen::kind_id(m), today - chrono::Duration::days(2));
        }
        s
    }
    const PAYMENT: &str = "examplepay <service@examplepay.invalid>";

    #[test]
    fn routine_mail_is_counted_on_the_last_line_not_listed() {
        let today = tw(2026, 11, 3);
        let payment = mail_id("b", PAYMENT, "【examplepay】定期定額 11/03 扣款 NT$1,000 通知", "本次扣款成功");
        let power = mail_id("p", "電力公司 <e@t>", "電子帳單", "繳費期限 11/20");
        let s = seen_twice(&[&payment], today);
        let d = digest(&[payment.clone(), power], today, &s).unwrap();
        assert!(d.text.starts_with("📬 信箱：挑出 1 封"), "the count leaves routine out: {}", d.text);
        assert!(d.text.contains("電子帳單"));
        assert_eq!(d.picked, 1);
        let last = d.text.lines().last().unwrap();
        assert!(last.starts_with("🔁 例行信 1 封沒列：examplepay｜【examplepay】定期定額"), "{}", d.text);
        assert!(last.contains("最近 7 天第 3 天"), "{last}");
        assert_eq!(d.text.matches("定期定額").count(), 1, "named once, on the last line only: {}", d.text);
        assert!(d.dated.iter().all(|(id, _)| id != "b"), "routine mail proposes no dates: {:?}", d.dated);
    }

    #[test]
    fn nothing_but_routine_sends_nothing() {
        let today = tw(2026, 11, 3);
        let payment = mail_id("b", PAYMENT, "定期定額 11/03 扣款通知", "");
        let s = seen_twice(&[&payment], today);
        assert!(digest(&[payment], today, &s).is_none());
    }

    #[test]
    fn first_two_days_are_still_listed() {
        let today = tw(2026, 11, 3);
        let payment = mail_id("b", PAYMENT, "定期定額扣款通知", "");
        let mut s = seen::Seen::default();
        s.mark(&seen::kind_id(&payment), today - chrono::Duration::days(1));
        let d = digest(&[payment], today, &s).unwrap();
        assert!(d.text.contains("・examplepay｜定期定額扣款通知"), "{}", d.text);
        assert!(!d.text.contains("例行信"), "{}", d.text);
    }

    #[test]
    fn security_and_failure_mail_are_listed_even_when_routine() {
        let today = tw(2026, 11, 3);
        let sec = mail_id("s", "Google <no-reply@accounts.google.com>", "安全性快訊", "新裝置登入");
        let failed = mail_id("f", PAYMENT, "定期定額扣款通知", "扣款失敗：餘額不足");
        let s = seen_twice(&[&sec, &failed], today);
        let d = digest(&[sec, failed], today, &s).unwrap();
        assert_eq!(d.picked, 2, "{}", d.text);
        assert!(d.text.contains("・Google｜安全性快訊"), "{}", d.text);
        assert!(d.text.contains("・examplepay｜定期定額扣款通知"), "{}", d.text);
        assert!(!d.text.contains("例行信"), "{}", d.text);
    }

    #[test]
    fn the_routine_line_names_at_most_three_kinds() {
        let today = tw(2026, 11, 3);
        let ms: Vec<MailItem> = ["甲", "乙", "丙", "丁"]
            .iter()
            .enumerate()
            .map(|(i, w)| mail_id(&i.to_string(), &format!("s{i}@x.invalid"), &format!("{w}帳單"), ""))
            .collect();
        let extra = mail_id("9", "s0@x.invalid", "甲帳單 第二封", "");
        let refs: Vec<&MailItem> = ms.iter().collect();
        let s = seen_twice(&refs, today);
        let mut all = ms.clone();
        all.push(mail_id("n", "new@x.invalid", "新的帳單", ""));
        all.push(extra);
        let d = digest(&all, today, &s).unwrap();
        let last = d.text.lines().last().unwrap();
        // 甲帳單 第二封 has other letters (第二封) → a new kind, listed.
        assert!(d.text.contains("・s0@x.invalid｜甲帳單 第二封"), "{}", d.text);
        assert!(last.starts_with("🔁 例行信 4 封沒列："), "{last}");
        assert!(last.ends_with("…等 4 種"), "{last}");
        assert_eq!(last.matches("帳單（最近").count(), 3, "{last}");
    }

    #[test]
    fn sender_display_drops_address() {
        assert_eq!(sender_name("電力公司 <e@power.example.invalid>"), "電力公司");
        assert_eq!(sender_name("\"Agoda\" <a@b>"), "Agoda");
        assert_eq!(sender_name("e@x.invalid"), "e@x.invalid");
    }

    #[test]
    fn a_search_is_one_line_before_the_read_and_leaves_chats_out() {
        let read_from = Utc.timestamp_opt(1_793_600_000, 0).unwrap();
        assert_eq!(
            search_query("遊戲名稱\n收據  from:a.example", read_from),
            "遊戲名稱 收據 from:a.example before:1793600000 -in:chats"
        );
    }

    #[test]
    fn a_list_names_its_next_page_only_when_there_is_one() {
        assert_eq!(next_page(r#"{"messages":[{"id":"a"}],"nextPageToken":"p2"}"#), Some("p2".to_string()));
        assert_eq!(next_page(r#"{"messages":[{"id":"a"}]}"#), None);
        assert_eq!(next_page(r#"{"nextPageToken":""}"#), None);
        assert_eq!(next_page("not json"), None);
    }

    #[test]
    fn held_promotions_are_asked_for_by_tab_between_two_moments() {
        let from = Utc.timestamp_opt(1_793_500_000, 0).unwrap();
        let until = Utc.timestamp_opt(1_793_600_000, 0).unwrap();
        assert_eq!(held_query(from, until), "category:promotions after:1793500000 before:1793600000 -in:chats");
    }

    /// Nothing held back, a failed read, mail switched off: Gmail is not
    /// asked a second time and the read comes back as it went in.
    #[tokio::test]
    async fn a_read_with_nothing_held_back_is_left_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let t = Utc.timestamp_opt(1_793_600_000, 0).unwrap();
        let earlier = t - chrono::Duration::hours(4);
        let one = vec![msg("Shop <a@shop.invalid>", "本期帳單", "", &["INBOX"])];
        // An endpoint nothing listens on: any request would be an error.
        let _real_again = test_endpoint::set(dir.path().join("none.json"), "http://127.0.0.1:9/messages".into());
        assert_eq!(with_held_promotions(dir.path(), Ok(Some(one.clone())), t, t).await, Ok(Some(one.clone())));
        assert_eq!(with_held_promotions(dir.path(), Err("x".into()), earlier, t).await, Err("x".into()));
        assert_eq!(with_held_promotions(dir.path(), Ok(None), earlier, t).await, Ok(None));
    }

    #[test]
    fn fresh_reads_and_searches_share_the_metadata_fetch() {
        let src = include_str!("mod.rs");
        let cut = src.find(&["#[cfg", "(test)]"].concat()).map(|i| &src[..i]).unwrap_or(src);
        let prod: String = cut.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        let body = |head: &str| -> String {
            let start = prod.find(head).unwrap_or_else(|| panic!("{head} not found"));
            let rest = &prod[start + head.len()..];
            rest[..rest.find("\n}").unwrap_or(rest.len())].to_string()
        };
        let recent = body(&["pub async fn ", "fetch_recent("].concat());
        assert!(recent.contains(&["fetch_list(data_dir, ", "list_query(since), MAX_MESSAGES)"].concat()), "{recent}");
        let search = body(&["pub async fn ", "search("].concat());
        assert!(search.contains(&["fetch_list(data_dir, ", "search_query(&query, before), pick::LOOKUP_RESULTS + more)"].concat()), "{search}");
        let held = body(&["pub async fn ", "with_held_promotions("].concat());
        assert!(held.contains(&["fetch_list(data_dir, ", "held_query(from, until), MAX_HELD)"].concat()), "{held}");
        assert!(MAX_HELD > MAX_MESSAGES, "a day of promotions is more than one read's worth");
        let list = body(&["async fn ", "fetch_list("].concat());
        for needle in [["(\"format\", ", "\"metadata\")"].concat(), ["(\"q\", ", "q.clone())"].concat(), ["(\"maxResults\", ", "max.to_string())"].concat()] {
            assert!(list.contains(&needle), "fetch_list must use {needle}");
        }
    }

    /// No credential → neither the fresh read nor a search touches anything.
    #[tokio::test]
    async fn without_a_credential_nothing_is_read_or_searched() {
        if std::env::var(CREDENTIAL_ENV).is_ok() {
            return; // a real credential is configured here; this test must not use it
        }
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(fetch_recent(dir.path(), Utc::now()).await, Ok(None));
        assert_eq!(search(dir.path(), "收據".into(), Utc::now(), 0).await, Ok(None));
    }

    fn full(payload: serde_json::Value) -> String {
        serde_json::json!({"id": "abcdef1", "internalDate": "1773108000000", "payload": payload}).to_string()
    }

    fn b64(s: &str) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s.as_bytes())
    }

    #[test]
    fn a_message_is_read_from_its_plain_part_before_its_html_part() {
        let raw = full(serde_json::json!({
            "mimeType": "multipart/mixed",
            "parts": [
                {"mimeType": "multipart/alternative", "parts": [
                    {"mimeType": "text/html", "body": {"data": b64("<p>from html</p>")}},
                    {"mimeType": "TEXT/PLAIN", "body": {"data": format!("{}==", b64("  金額 1,280 元\r\n請於月底前繳  "))}},
                ]},
                {"mimeType": "text/plain", "filename": "note.txt", "body": {"data": b64("an attachment")}},
            ]
        }));
        assert_eq!(body_text(&raw).unwrap(), "金額 1,280 元\n請於月底前繳");
        // A message attached to an HTML-only mail: its own plain part is
        // inside the attachment, so the outer HTML is the text.
        let forwarded = full(serde_json::json!({
            "mimeType": "multipart/mixed",
            "parts": [
                {"mimeType": "message/rfc822", "filename": "old.eml", "parts": [
                    {"mimeType": "text/plain", "body": {"data": b64("inside the attachment")}},
                ]},
                {"mimeType": "text/html", "body": {"data": b64("<p>the outer text</p>")}},
            ]
        }));
        assert_eq!(body_text(&forwarded).unwrap(), "the outer text");
    }

    #[test]
    fn an_html_only_message_loses_its_markup_and_an_attachment_is_never_the_text() {
        let html = "<html><head><title>t</title><style>p{color:red}</style></head><body><!-- hidden -->\
                    <script>alert(1)</script><p>Hello&nbsp;there</p><div>line&amp;two<br>three</div>\n\n\n<table><tr><td>a</td><td>b</td></tr></table></body></html>";
        let raw = full(serde_json::json!({"mimeType": "text/html", "body": {"data": b64(html)}}));
        assert_eq!(body_text(&raw).unwrap(), "Hello there\nline&two\nthree\n\nab");
        let only_attached = full(serde_json::json!({
            "mimeType": "multipart/mixed",
            "parts": [{"mimeType": "text/plain", "filename": "note.txt", "body": {"data": b64("an attachment")}},
                      {"mimeType": "text/plain", "body": {"data": ""}}]
        }));
        assert_eq!(body_text(&only_attached).unwrap(), "");
        assert_eq!(body_text(&serde_json::json!({"id": "x"}).to_string()).unwrap(), "");
        assert!(body_text("not json").is_err());
        let broken = full(serde_json::json!({"mimeType": "text/plain", "body": {"data": "!!!"}}));
        assert!(body_text(&broken).is_err());
    }

    #[test]
    fn a_turn_s_search_is_one_line_and_covers_the_whole_mailbox() {
        assert_eq!(find_query("  from:shop \n bill "), "from:shop bill -in:chats");
    }

    #[test]
    fn the_grant_is_the_credential_file_being_there() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("gmail-oauth.json");
        let _real_again = test_endpoint::set(path.clone(), "http://127.0.0.1:9/messages".into());
        assert!(!granted(dir.path()));
        std::fs::write(&path, "{}").unwrap();
        assert!(granted(dir.path()));
    }

    /// A body is fetched in exactly one place, and the turn's search goes
    /// through the same metadata fetch as every other list.
    #[test]
    fn only_read_text_fetches_a_body_and_find_shares_the_metadata_fetch() {
        let src = include_str!("mod.rs");
        let cut = src.find(&["#[cfg", "(test)]"].concat()).map(|i| &src[..i]).unwrap_or(src);
        let prod: String = cut.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        let body = |head: &str| -> String {
            let start = prod.find(head).unwrap_or_else(|| panic!("{head} not found"));
            let rest = &prod[start + head.len()..];
            rest[..rest.find("\n}").unwrap_or(rest.len())].to_string()
        };
        let full = ["(\"format\", ", "\"full\")"].concat();
        assert_eq!(prod.matches(&full).count(), 1, "one place asks Gmail for a body");
        assert!(body(&["pub async fn ", "read_text("].concat()).contains(&full));
        let find = body(&["pub async fn ", "find("].concat());
        assert!(find.contains(&["fetch_list(data_dir, ", "find_query(query), max)"].concat()), "{find}");
    }
}
