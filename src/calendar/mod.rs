
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::Duration;

use base64::Engine;
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::schema::CalendarSpec;

pub const ALWAYS_DAYS: i64 = 3;
/// Days off are announced this far ahead in every turn.
pub const HOLIDAY_AHEAD_DAYS: i64 = 7;
/// The full list's horizon.
pub const FULL_DAYS: i64 = 14;
/// An unchanged full list is shown again after this long anyway — a session
/// may have been compacted or reset in between and lost the earlier copy.
pub const FULL_REPEAT_AFTER: chrono::Duration = chrono::Duration::hours(6);
/// A calendar fetched more recently than this is not fetched again.
pub const FRESH_FOR: chrono::Duration = chrono::Duration::seconds(60);
/// Holiday calendars: once a day is plenty.
pub const HOLIDAY_FRESH_FOR: chrono::Duration = chrono::Duration::hours(24);
pub const RETRY_FIRST: chrono::Duration = chrono::Duration::minutes(15);
/// Longest a turn waits for Google before using the local copy.
pub const REFRESH_TIMEOUT: Duration = Duration::from_secs(2);
pub const BACKGROUND_EVERY: Duration = Duration::from_secs(15 * 60);
/// Longest a `[KAGE_CAL]` query outside the mirror waits for Google.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// Mirror window: this many days back …
pub const MIRROR_PAST_DAYS: i64 = 7;
/// … and this many ahead (holiday calendars: [`HOLIDAY_MIRROR_FUTURE_DAYS`]).
pub const MIRROR_FUTURE_DAYS: i64 = 180;
/// Holiday mirror horizon — long enough to plan next year's trips.
pub const HOLIDAY_MIRROR_FUTURE_DAYS: i64 = 400;
/// Longest range one `[KAGE_CAL]` may ask for.
pub const MAX_QUERY_DAYS: i64 = 400;
/// Most `[KAGE_CAL]` queries honoured per reply.
pub const MAX_QUERIES_PER_REPLY: usize = 3;
/// Default key file, relative to the data dir.
pub const DEFAULT_KEY_FILE: &str = "gcal-sa.json";
/// Environment override for the key file path.
pub const KEY_ENV: &str = "KAGE_GCAL_SA_KEY";
const SCOPE: &str = "https://www.googleapis.com/auth/calendar";
const TOKEN_TTL_SECS: i64 = 600;

// ───────────────────────────── credentials ─────────────────────────────

/// The fields of a Google service-account key file kage uses.
#[derive(Debug, Clone, Deserialize)]
pub struct ServiceAccountKey {
    /// The account's e-mail — the identity the owner shares calendars with.
    pub client_email: String,
    /// PKCS#8 PEM private key. Never logged, never leaves the process.
    pub private_key: String,
    /// OAuth2 token endpoint.
    #[serde(default = "default_token_uri")]
    pub token_uri: String,
}

fn default_token_uri() -> String {
    "https://oauth2.googleapis.com/token".to_string()
}

/// Where the key file lives: `KAGE_GCAL_SA_KEY` when set, else
/// `<data_dir>/gcal-sa.json`.
pub fn key_path(data_dir: &Path) -> PathBuf {
    key_path_from(data_dir, std::env::var(KEY_ENV).ok().as_deref())
}

/// [`key_path`] with the override injected, so the rule is testable without
/// touching process-global environment.
pub fn key_path_from(data_dir: &Path, override_: Option<&str>) -> PathBuf {
    match override_.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => data_dir.join(DEFAULT_KEY_FILE),
    }
}

/// Read and parse the key file. The private key stays inside the struct.
pub fn load_key(path: &Path) -> Result<ServiceAccountKey, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let key: ServiceAccountKey = serde_json::from_str(&raw)
        .map_err(|e| format!("{}: not a service-account key: {e}", path.display()))?;
    if key.client_email.trim().is_empty() || key.private_key.trim().is_empty() {
        return Err(format!("{}: client_email / private_key missing", path.display()));
    }
    Ok(key)
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Decode the Base64 body of a PEM document.
pub fn pem_to_der(pem: &str) -> Result<Vec<u8>, String> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect();
    if body.is_empty() {
        return Err("private_key: empty PEM".to_string());
    }
    base64::engine::general_purpose::STANDARD
        .decode(body.as_bytes())
        .map_err(|e| format!("private_key: PEM body is not base64: {e}"))
}

/// The RS256 JWT for the OAuth2 JWT-bearer grant. `now` is injectable so the
/// claims are testable; the assertion is valid for [`TOKEN_TTL_SECS`].
pub fn build_assertion(key: &ServiceAccountKey, now: DateTime<Utc>) -> Result<String, String> {
    let header = b64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = serde_json::json!({
        "iss": key.client_email,
        "scope": SCOPE,
        "aud": key.token_uri,
        "iat": now.timestamp(),
        "exp": now.timestamp() + TOKEN_TTL_SECS,
    });
    let claims = b64url(claims.to_string().as_bytes());
    let signing_input = format!("{header}.{claims}");
    let der = pem_to_der(&key.private_key)?;
    let pair = ring::signature::RsaKeyPair::from_pkcs8(&der)
        .map_err(|e| format!("private_key: not a usable PKCS#8 RSA key: {e}"))?;
    let mut sig = vec![0u8; pair.public().modulus_len()];
    pair.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        signing_input.as_bytes(),
        &mut sig,
    )
    .map_err(|e| format!("sign: {e}"))?;
    Ok(format!("{signing_input}.{}", b64url(&sig)))
}

/// Decode a JWT's header and claims (no verification) — for tests and for a
/// human reading a failed token exchange.
pub fn decode_jwt(jwt: &str) -> Result<(serde_json::Value, serde_json::Value), String> {
    let mut parts = jwt.split('.');
    let (Some(h), Some(c), Some(_sig), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err("not a three-part JWT".to_string());
    };
    let dec = |s: &str| -> Result<serde_json::Value, String> {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(s.as_bytes())
            .map_err(|e| format!("jwt segment: {e}"))?;
        serde_json::from_slice(&bytes).map_err(|e| format!("jwt segment json: {e}"))
    };
    Ok((dec(h)?, dec(c)?))
}

/// Verify a JWT against the key's own public key — proves the signature is
/// real RS256 over the exact signing input, not merely 256 bytes long.
pub fn verify_with_key(key: &ServiceAccountKey, jwt: &str) -> Result<(), String> {
    let der = pem_to_der(&key.private_key)?;
    let pair = ring::signature::RsaKeyPair::from_pkcs8(&der).map_err(|e| format!("key: {e}"))?;
    let (input, sig) = jwt.rsplit_once('.').ok_or("not a JWT")?;
    let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(sig.as_bytes())
        .map_err(|e| format!("signature: {e}"))?;
    let public = ring::signature::UnparsedPublicKey::new(
        &ring::signature::RSA_PKCS1_2048_8192_SHA256,
        pair.public().as_ref(),
    );
    public
        .verify(input.as_bytes(), &sig)
        .map_err(|_| "signature does not verify".to_string())
}

// ───────────────────────────── data ─────────────────────────────

/// One calendar event, normalised from Google's shape.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Event {
    /// RFC 3339 for timed events, `YYYY-MM-DD` for all-day ones.
    pub start: String,
    /// Same shape as `start`. For all-day events Google's end is exclusive.
    pub end: String,
    /// `start`/`end` are dates, not instants.
    pub all_day: bool,
    /// Title; `（無標題）` when Google has none.
    pub summary: String,
    /// Free-text location, when any.
    #[serde(default)]
    pub location: Option<String>,
    /// Holiday calendars only: a day off (Google's description 「國定假日」),
    /// as opposed to an observance such as 冬至 or 元宵 (「假日節慶」).
    #[serde(default)]
    pub day_off: bool,
    /// Google's event id, when known.
    #[serde(default)]
    pub id: Option<String>,
    /// E-mail of whoever created the event — how kage tells its own writes
    /// (the service account) from a family member's.
    #[serde(default)]
    pub creator: Option<String>,
}

/// Words nearly every booking or notice title carries. Sharing one says
/// nothing about being the same event — 「訂房確認」 from two hotels — so they
/// are cut out before titles are compared.
const GENERIC_TITLE_WORDS: &[&str] = &[
    "訂房", "訂位", "訂單", "訂購", "預約", "預訂", "確認", "通知", "提醒", "感謝", "謝謝", "入住", "退房",
    "住宿", "飯店", "酒店", "旅館", "民宿", "行程", "活動", "報名", "付款", "繳費", "收據", "發票", "憑證",
    "取消", "變更", "成功", "完成", "您的", "我們", "時間", "日期", "地點", "今天", "明天", "線上", "電子",
    "會員", "服務", "資訊", "重要", "最新", "歡迎", "相關", "提供", "登記",
];

/// The same for Latin words (only words of four letters or more count at all).
const GENERIC_LATIN_WORDS: &[&str] = &[
    "booking", "confirmation", "confirmed", "reservation", "reminder", "order", "your", "hotel", "check",
    "notice", "receipt", "invoice", "update", "trip", "travel", "from", "with", "this", "that", "thank",
    "thanks",
];

fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}')
}

/// What in a title can tell one event from another, after
/// [`GENERIC_TITLE_WORDS`] are cut out:
/// - its stretches of Chinese, compared two characters at a time (「小島」
///   「藍天」 need no word segmenter);
/// - its Latin words of four or more characters with a letter in them
///   (「DEMOEXPO」, 「Zoom」);
/// - its codes: six or more letters *and* digits mixed (a booking code).
///
/// Bare numbers — years, times, amounts — are not names.
fn title_parts(
    title: &str,
) -> (Vec<Vec<char>>, std::collections::HashSet<String>, std::collections::HashSet<String>) {
    let mut text = title.to_lowercase();
    for g in GENERIC_TITLE_WORDS {
        text = text.replace(g, " ");
    }
    let mut runs = Vec::new();
    let mut words = std::collections::HashSet::new();
    let mut codes = std::collections::HashSet::new();
    let mut run: Vec<char> = Vec::new();
    let mut word = String::new();
    for c in text.chars().chain(std::iter::once(' ')) {
        if is_cjk(c) {
            run.push(c);
        } else if !run.is_empty() {
            runs.push(std::mem::take(&mut run));
        }
        if c.is_ascii_alphanumeric() {
            word.push(c);
        } else {
            if word.len() >= 4
                && word.chars().any(|ch| ch.is_ascii_alphabetic())
                && !GENERIC_LATIN_WORDS.contains(&word.as_str())
            {
                if word.len() >= 6 && word.chars().any(|ch| ch.is_ascii_digit()) {
                    codes.insert(word.clone());
                } else {
                    words.insert(word.clone());
                }
            }
            word.clear();
        }
    }
    (runs, words, codes)
}

/// Every two-character piece of the runs.
fn pairs_of(runs: &[Vec<char>]) -> std::collections::HashSet<String> {
    runs.iter().flat_map(|r| r.windows(2).map(|w| w.iter().collect::<String>())).collect()
}

/// How many pieces of two characters, side by side and not overlapping, `runs`
/// shares with `other`. 「台北市」 is one piece, not two (台北＋北市) — so a
/// three-character place name in both titles does not pass for two things
/// in common .
fn disjoint_shared(runs: &[Vec<char>], other: &std::collections::HashSet<String>) -> usize {
    let mut n = 0;
    for run in runs {
        let mut i = 0;
        while i + 1 < run.len() {
            let piece: String = run[i..i + 2].iter().collect();
            if other.contains(&piece) {
                n += 1;
                i += 2;
            } else {
                i += 1;
            }
        }
    }
    n
}

/// Do two titles name the same thing? A shared code (a booking number) is
/// enough on its own. Otherwise they must share two things — non-overlapping
/// pieces of Chinese and Latin words, each counting one — or one, when either
/// title has room for only one (「會議」, 「DEMOEXPO 報名確認」). One shared place
/// name (「北區」, 「台北市」) or platform (「Zoom」) is not enough when both
/// titles say more (review of #350, rounds 1 and 2).
pub(crate) fn same_thing(a: &str, b: &str) -> bool {
    let (ar, aw, ac) = title_parts(a);
    let (br, bw, bc) = title_parts(b);
    if ac.intersection(&bc).next().is_some() {
        return true;
    }
    let room = |runs: &[Vec<char>], words: &std::collections::HashSet<String>| {
        runs.iter().map(|r| r.len() / 2).sum::<usize>() + words.len()
    };
    let need = 2.min(room(&ar, &aw)).min(room(&br, &bw));
    if need == 0 {
        return false;
    }
    let pieces = disjoint_shared(&ar, &pairs_of(&br)).min(disjoint_shared(&br, &pairs_of(&ar)));
    pieces + aw.intersection(&bw).count() >= need
}

pub fn duplicate_of<'a>(add: &Event, existing: &'a [Event], tz: &FixedOffset) -> Option<&'a Event> {
    let (from, to) = event_span(add, tz)?;
    existing
        .iter()
        .find(|e| overlaps(e, from, to, tz) && same_thing(&add.summary, &e.summary))
}

/// Same event as far as a person is concerned: when, what, where. Ids and
/// creators are left out so copies written before those fields existed still
/// compare equal.
pub fn same_content(a: &Event, b: &Event) -> bool {
    a.start == b.start
        && a.end == b.end
        && a.all_day == b.all_day
        && a.summary == b.summary
        && a.location == b.location
}

/// Where an event stands in Google compared with how a proposal saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Freshness {
    /// Unchanged — safe to write.
    Same,
    /// Someone changed it after the proposal; this is how it is now.
    Changed(Event),
    /// It is no longer on the calendar.
    Gone,
}

/// Compare Google's current copy with the event a proposal was built from.
/// Pure. Uses [`same_content`]: when, what, where — not ids or creators.
pub fn freshness(original: &Event, current: Option<&Event>) -> Freshness {
    match current {
        None => Freshness::Gone,
        Some(c) if same_content(original, c) => Freshness::Same,
        Some(c) => Freshness::Changed(c.clone()),
    }
}

pub fn normalize_holiday_name(name: &str) -> String {
    name.replace("厂礼拜", "補假").trim().to_string()
}

/// Parse one page of Google's `events.list`: events (cancelled ones dropped)
/// and the next page token. `holidays` reads the day-off flag from the
/// description and normalises names.
pub fn parse_events(body: &str, holidays: bool) -> Result<(Vec<Event>, Option<String>), String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("events json: {e}"))?;
    let mut out: Vec<Event> = v
        .get("items")
        .and_then(|i| i.as_array())
        .into_iter()
        .flatten()
        .filter_map(|it| parse_item(it, holidays))
        .collect();
    out.sort_by(|a, b| a.start.cmp(&b.start));
    let next = v.get("nextPageToken").and_then(|t| t.as_str()).map(String::from);
    Ok((out, next))
}

/// Google's answer for one event (`events.get`): `None` when it has been
/// cancelled (deleted). Same normalisation as [`parse_events`], so a fresh
/// read compares equal to kage's copy when nothing changed.
pub fn parse_single_event(body: &str) -> Result<Option<Event>, String> {
    let it: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("event json: {e}"))?;
    if it.get("status").and_then(|s| s.as_str()) == Some("cancelled") {
        return Ok(None);
    }
    parse_item(&it, false).map(Some).ok_or_else(|| "event has no start".to_string())
}

/// One item of Google's event shape; `None` when cancelled or startless.
fn parse_item(it: &serde_json::Value, holidays: bool) -> Option<Event> {
    {
        if it.get("status").and_then(|s| s.as_str()) == Some("cancelled") {
            return None;
        }
        let pick = |k: &str| -> Option<(String, bool)> {
            let o = it.get(k)?;
            if let Some(d) = o.get("date").and_then(|d| d.as_str()) {
                return Some((d.to_string(), true));
            }
            o.get("dateTime").and_then(|d| d.as_str()).map(|d| (d.to_string(), false))
        };
        let (start, all_day) = pick("start")?;
        let end = pick("end").map(|(e, _)| e).unwrap_or_else(|| start.clone());
        let raw = it
            .get("summary")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("（無標題）");
        let summary = if holidays { normalize_holiday_name(raw) } else { raw.to_string() };
        let location = it
            .get("location")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let description = it.get("description").and_then(|s| s.as_str()).unwrap_or("").trim_start();
        let day_off = holidays && (description.starts_with("國定假日") || description.starts_with("Public holiday"));
        let id = it.get("id").and_then(|s| s.as_str()).map(String::from);
        let creator = it
            .get("creator")
            .and_then(|c| c.get("email"))
            .and_then(|s| s.as_str())
            .map(String::from);
        Some(Event {
            start,
            end,
            all_day,
            summary,
            location,
            day_off,
            id,
            creator,
        })
    }
}

/// kage's copy of one calendar — what `<data_dir>/calendar/<name>.json` holds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CalendarCache {
    /// Display name from config.
    pub name: String,
    /// Google calendar id.
    pub id: String,
    /// A public-holiday calendar (see [`CalendarSpec::holidays`]).
    #[serde(default)]
    pub holidays: bool,
    /// Last successful fetch. `None` = never succeeded.
    pub synced_at: Option<DateTime<Utc>>,
    /// Last attempt, successful or not — what the freshness rule keys on, so
    /// an outage costs one request a minute, not one per turn.
    #[serde(default)]
    pub attempted_at: Option<DateTime<Utc>>,
    /// The span the events below cover.
    #[serde(default)]
    pub window_from: Option<DateTime<Utc>>,
    /// End of that span (exclusive).
    #[serde(default)]
    pub window_to: Option<DateTime<Utc>>,
    /// Events as of `synced_at`.
    pub events: Vec<Event>,
    /// Last failure, kept until a fetch succeeds.
    pub last_error: Option<String>,
    /// When that failure happened.
    pub last_error_at: Option<DateTime<Utc>>,
    /// Failed attempts in a row since the last success (0 = healthy) — what
    /// [`retry_window`] backs off on.
    #[serde(default)]
    pub failures: u32,
}

impl CalendarCache {
    /// An empty copy for a calendar never fetched.
    pub fn empty(spec: &CalendarSpec) -> Self {
        Self {
            name: spec.name.clone(),
            id: spec.id.clone(),
            holidays: spec.holidays,
            synced_at: None,
            attempted_at: None,
            window_from: None,
            window_to: None,
            events: Vec::new(),
            last_error: None,
            last_error_at: None,
            failures: 0,
        }
    }
}

fn safe_file_stem(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// `<data_dir>/calendar/<name>.json`.
pub fn cache_path(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join("calendar").join(format!("{}.json", safe_file_stem(name)))
}

/// Read a copy; `None` when absent or unreadable (a bad file is a missing
/// file, never a crash).
pub fn read_cache(path: &Path) -> Option<CalendarCache> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Write a copy atomically.
pub fn write_cache(path: &Path, cache: &CalendarCache) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(cache).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, body).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Should a calendar last attempted at `attempted_at` be fetched now? Never
/// attempted → yes; attempted in the future (clock moved back) → yes.
pub fn needs_refresh(attempted_at: Option<DateTime<Utc>>, now: DateTime<Utc>, ttl: chrono::Duration) -> bool {
    match attempted_at {
        None => true,
        Some(t) => t > now || now - t >= ttl,
    }
}

fn ttl_for(spec: &CalendarSpec) -> chrono::Duration {
    if spec.holidays { HOLIDAY_FRESH_FOR } else { FRESH_FOR }
}

/// How long after an attempt the next one is due, given `failures` in a row:
/// healthy → `ttl`; failing → [`RETRY_FIRST`] × 2^(failures−1), capped at
/// `ttl` (a failure never makes a calendar refresh *less* often).
pub fn retry_window(ttl: chrono::Duration, failures: u32) -> chrono::Duration {
    if failures == 0 {
        return ttl;
    }
    // 15 min × 2^20 is far past any window, so capping the doublings there
    // keeps the shift and the product in range without a guard to get wrong.
    let doublings = (failures - 1).min(RETRY_MAX_DOUBLINGS);
    (RETRY_FIRST * (1i32 << doublings)).min(ttl)
}

/// Doublings past this change nothing (see [`retry_window`]).
const RETRY_MAX_DOUBLINGS: u32 = 20;

/// Is this calendar's copy due for a fetch now? A copy written before
/// `failures` existed but holding an error counts as one failure.
fn is_due(spec: &CalendarSpec, cache: Option<&CalendarCache>, now: DateTime<Utc>) -> bool {
    let attempted = cache.and_then(|c| c.attempted_at);
    let failures = cache.map_or(0, |c| {
        let failing = c.last_error_at.is_some_and(|e| c.synced_at.is_none_or(|ok| e > ok));
        if failing { c.failures.max(1) } else { c.failures }
    });
    needs_refresh(attempted, now, retry_window(ttl_for(spec), failures))
}

/// Count an attempt: a success resets the run of failures, a failure adds one.
fn note_attempt(c: &mut CalendarCache, ok: bool) {
    c.failures = if ok { 0 } else { c.failures.saturating_add(1) };
}

/// Does this calendar reach this agent? Empty `agents` = every agent.
pub fn visible_to(spec: &CalendarSpec, agent: &str) -> bool {
    spec.agents.is_empty() || spec.agents.iter().any(|a| a == agent)
}

// ───────────────────────────── time & lines ─────────────────────────────

/// Midnight (Taipei) of today + `days`, as UTC.
pub fn day_start(now: DateTime<Utc>, tz: &FixedOffset, days: i64) -> DateTime<Utc> {
    let date = now.with_timezone(tz).date_naive() + chrono::Duration::days(days);
    midnight(date, tz)
}

fn midnight(date: NaiveDate, tz: &FixedOffset) -> DateTime<Utc> {
    let naive = date.and_hms_opt(0, 0, 0).expect("midnight exists");
    tz.from_local_datetime(&naive)
        .single()
        .expect("fixed offset has no gaps")
        .with_timezone(&Utc)
}

/// The instants an event covers. All-day events span whole Taipei days.
pub fn event_span(e: &Event, tz: &FixedOffset) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    if e.all_day {
        let s = NaiveDate::parse_from_str(&e.start, "%Y-%m-%d").ok()?;
        let en = NaiveDate::parse_from_str(&e.end, "%Y-%m-%d").unwrap_or(s + chrono::Duration::days(1));
        let en = en.max(s + chrono::Duration::days(1));
        Some((midnight(s, tz), midnight(en, tz)))
    } else {
        let s = DateTime::parse_from_rfc3339(&e.start).ok()?.with_timezone(&Utc);
        let en = DateTime::parse_from_rfc3339(&e.end)
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or(s);
        Some((s, en.max(s)))
    }
}

/// Does the event touch `[from, to)`? A zero-length event counts at its start.
pub fn overlaps(e: &Event, from: DateTime<Utc>, to: DateTime<Utc>, tz: &FixedOffset) -> bool {
    match event_span(e, tz) {
        Some((s, en)) => s < to && (en > from || s >= from),
        None => false,
    }
}

fn weekday_zh(d: chrono::Weekday) -> &'static str {
    ["一", "二", "三", "四", "五", "六", "日"][d.num_days_from_monday() as usize]
}

fn day_label(date: NaiveDate) -> String {
    format!("{}（{}）", date.format("%m/%d"), weekday_zh(date.weekday()))
}

pub fn event_line(e: &Event, tz: &FixedOffset) -> String {
    let place = e
        .location
        .as_deref()
        .map(|l| format!(" @{l}"))
        .unwrap_or_default();
    if e.all_day {
        let start = NaiveDate::parse_from_str(&e.start, "%Y-%m-%d");
        let end = NaiveDate::parse_from_str(&e.end, "%Y-%m-%d");
        return match (start, end) {
            (Ok(s), Ok(en)) if en > s + chrono::Duration::days(1) => format!(
                "{}全天（至 {}）{}{place}",
                day_label(s),
                day_label(en - chrono::Duration::days(1)),
                e.summary
            ),
            (Ok(s), _) => format!("{}全天 {}{place}", day_label(s), e.summary),
            _ => format!("{} 全天 {}{place}", e.start, e.summary),
        };
    }
    let start = DateTime::parse_from_rfc3339(&e.start).map(|t| t.with_timezone(tz));
    let end = DateTime::parse_from_rfc3339(&e.end).map(|t| t.with_timezone(tz));
    match (start, end) {
        (Ok(s), Ok(en)) => {
            let end_part = if en.date_naive() == s.date_naive() {
                en.format("%H:%M").to_string()
            } else {
                format!("{}{}", day_label(en.date_naive()), en.format("%H:%M"))
            };
            format!("{}{}–{} {}{place}", day_label(s.date_naive()), s.format("%H:%M"), end_part, e.summary)
        }
        (Ok(s), Err(_)) => format!("{}{} {}{place}", day_label(s.date_naive()), s.format("%H:%M"), e.summary),
        _ => format!("{} {}{place}", e.start, e.summary),
    }
}

/// Characters for event codes — no 0/1/i/l/o, so a code read aloud or
/// retyped is not mistaken for another.
pub const REF_ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyz";
/// Length of an event code.
pub const REF_LEN: usize = 5;

pub fn event_ref(google_id: &str) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, google_id.as_bytes());
    let mut n = u64::from_be_bytes(d.as_ref()[..8].try_into().expect("a digest has 8 bytes"));
    let base = REF_ALPHABET.len() as u64;
    (0..REF_LEN)
        .map(|_| {
            let c = REF_ALPHABET[(n % base) as usize] as char;
            n /= base;
            c
        })
        .collect()
}

/// [`event_line`] plus ` #code` — for what agents read. What the family reads
/// (the digest, the reminders, the buttons) stays without codes.
pub fn event_line_ref(e: &Event, tz: &FixedOffset) -> String {
    match e.id.as_deref() {
        Some(id) => format!("{} #{}", event_line(e, tz), event_ref(id)),
        None => event_line(e, tz),
    }
}

/// A holiday, with whether it is a day off.
pub fn holiday_line(e: &Event) -> String {
    let date = NaiveDate::parse_from_str(&e.start, "%Y-%m-%d")
        .map(day_label)
        .unwrap_or_else(|_| e.start.clone());
    let kind = if e.day_off { "放假" } else { "節慶，不放假" };
    format!("{date}{}（{kind}）", e.summary)
}

fn fmt_local(t: DateTime<Utc>, tz: &FixedOffset) -> String {
    t.with_timezone(tz).format("%m/%d %H:%M").to_string()
}

/// A warning line when the latest fetch failed after the last success.
pub fn stale_warning(c: &CalendarCache, tz: &FixedOffset) -> Option<String> {
    match (c.last_error_at, c.synced_at) {
        (Some(err_at), ok) if ok.is_none_or(|ok| err_at > ok) => Some(format!(
            "⚠ {} 最近一次更新失敗（{}）：{}。{}\n",
            c.name,
            fmt_local(err_at, tz),
            c.last_error.as_deref().unwrap_or("未知錯誤"),
            match ok {
                Some(ok) => format!("以下是 {} 的資料，可能已過時。", fmt_local(ok, tz)),
                None => "目前沒有它的任何資料。".to_string(),
            }
        )),
        (None, None) => Some(format!("⚠ {} 還沒讀到任何資料。\n", c.name)),
        _ => None,
    }
}

fn fingerprint(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

// ───────────────────────────── the per-turn block ─────────────────────────────

/// What one turn carries, and the fingerprint of the full list when this
/// block included it (to be recorded with [`mark_seen`] once the turn ran).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnBlock {
    /// Text to prepend to the turn input. Empty = nothing to say.
    pub text: String,
    /// `Some` when the full list is in `text`.
    pub full_hash: Option<u64>,
}

/// Compose a turn's calendar block from kage's copies. Pure: everything it
/// needs is passed in.
///
/// `last_full` is what this agent was last shown in full (fingerprint, when);
/// `force_full` is for turns with no history (cron).
pub fn compose_turn_block(
    calendars: &[&CalendarCache],
    holidays: &[&CalendarCache],
    now: DateTime<Utc>,
    tz: &FixedOffset,
    last_full: Option<(u64, DateTime<Utc>)>,
    force_full: bool,
) -> TurnBlock {
    if calendars.is_empty() && holidays.is_empty() {
        return TurnBlock::default();
    }
    let today = day_start(now, tz, 0);
    let slice_end = day_start(now, tz, ALWAYS_DAYS);
    let holiday_end = day_start(now, tz, HOLIDAY_AHEAD_DAYS);
    let full_end = day_start(now, tz, FULL_DAYS);
    let label = calendars.len() > 1;
    let tagged = |c: &CalendarCache, e: &Event| -> String {
        if label {
            format!("［{}］{}", c.name, event_line_ref(e, tz))
        } else {
            event_line_ref(e, tz)
        }
    };
    let sort_key = |e: &Event| event_span(e, tz).map(|(s, _)| s);

    let mut s = String::from("\n\n== 行事曆（kage 剛從 Google 日曆更新；只讀；其他期間用 [KAGE_CAL] 查）==\n");
    for c in calendars.iter().chain(holidays.iter()) {
        if let Some(w) = stale_warning(c, tz) {
            s.push_str(&w);
        }
    }

    // Every turn: the next three days …
    let mut slice: Vec<(Option<DateTime<Utc>>, String)> = Vec::new();
    for c in calendars {
        for e in c.events.iter().filter(|e| overlaps(e, today, slice_end, tz)) {
            slice.push((sort_key(e), tagged(c, e)));
        }
    }
    slice.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    s.push_str(&format!("今天起 {ALWAYS_DAYS} 天：\n"));
    if slice.is_empty() {
        s.push_str("（沒有行程）\n");
    } else {
        for (_, line) in &slice {
            s.push_str(line);
            s.push('\n');
        }
    }
    // … and the days off within a week.
    let days_off: Vec<String> = holidays
        .iter()
        .flat_map(|c| c.events.iter())
        .filter(|e| e.day_off && overlaps(e, today, holiday_end, tz))
        .map(holiday_line)
        .collect();
    if !days_off.is_empty() {
        s.push_str(&format!("{HOLIDAY_AHEAD_DAYS} 天內放假：{}\n", days_off.join("、")));
    }

    // The 14-day list, when it is news.
    let mut full: Vec<(Option<DateTime<Utc>>, String)> = Vec::new();
    let mut count = 0usize;
    for c in calendars {
        for e in c.events.iter().filter(|e| overlaps(e, today, full_end, tz)) {
            full.push((sort_key(e), tagged(c, e)));
            count += 1;
        }
    }
    for c in holidays {
        for e in c.events.iter().filter(|e| overlaps(e, today, full_end, tz)) {
            full.push((sort_key(e), holiday_line(e)));
        }
    }
    full.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let body: String = full.iter().map(|(_, l)| format!("{l}\n")).collect();
    let hash = fingerprint(&body);
    let include = force_full
        || match last_full {
            None => true,
            Some((h, at)) => h != hash || now - at >= FULL_REPEAT_AFTER,
        };
    if include {
        s.push_str(&format!("{FULL_DAYS} 天內（{count} 筆行程）：\n"));
        if body.is_empty() {
            s.push_str("（沒有行程）\n");
        } else {
            s.push_str(&body);
        }
        TurnBlock {
            text: s,
            full_hash: Some(hash),
        }
    } else {
        s.push_str(&format!(
            "{FULL_DAYS} 天內共 {count} 筆行程，和之前給你的完整清單相同，這次不重列；要看完整或其他期間用 [KAGE_CAL]。\n"
        ));
        TurnBlock {
            text: s,
            full_hash: None,
        }
    }
}

// ───────────────────────────── [KAGE_CAL] queries ─────────────────────────────

/// One `[KAGE_CAL: from, to(, cal=name)]` request. Dates inclusive, Taipei.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalQuery {
    /// First day.
    pub from: NaiveDate,
    /// Last day (inclusive).
    pub to: NaiveDate,
    /// Restrict to one calendar by name.
    pub cal: Option<String>,
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .or_else(|_| NaiveDate::parse_from_str(s, "%Y/%m/%d"))
        .ok()
}

fn parse_cal_line(line: &str) -> Result<CalQuery, String> {
    let inner = line
        .strip_prefix("[KAGE_CAL:")
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or("")
        .trim();
    let mut cal = None;
    let mut dates: Vec<String> = Vec::new();
    for part in inner.split([',', '，']) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some(c) = p.strip_prefix("cal=") {
            let c = c.trim().trim_matches('"').trim();
            if !c.is_empty() {
                cal = Some(c.to_string());
            }
            continue;
        }
        for d in p.split(['~', '～']) {
            let d = d.trim();
            if !d.is_empty() {
                dates.push(d.to_string());
            }
        }
    }
    if dates.len() != 2 {
        return Err(format!("看不懂 {line}：要寫成 [KAGE_CAL: 2026-11-01, 2026-11-30]"));
    }
    let from = parse_date(&dates[0]).ok_or_else(|| format!("看不懂日期 {:?}（用 YYYY-MM-DD）", dates[0]))?;
    let to = parse_date(&dates[1]).ok_or_else(|| format!("看不懂日期 {:?}（用 YYYY-MM-DD）", dates[1]))?;
    if to < from {
        return Err(format!("{line}：結束日早於開始日"));
    }
    if (to - from).num_days() + 1 > MAX_QUERY_DAYS {
        return Err(format!("{line}：一次最多查 {MAX_QUERY_DAYS} 天"));
    }
    Ok(CalQuery { from, to, cal })
}

/// Strip `[KAGE_CAL: …]` lines out of a reply: cleaned text, parsed queries
/// (at most [`MAX_QUERIES_PER_REPLY`]), and reasons for the ones refused. A
/// marker owns its whole line; one merely mentioned mid-sentence stays text.
pub fn extract_cal_markers(text: &str) -> (String, Vec<CalQuery>, Vec<String>) {
    let mut cleaned: Vec<&str> = Vec::new();
    let mut queries = Vec::new();
    let mut rejects = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if !(t.starts_with("[KAGE_CAL:") && t.ends_with(']')) {
            cleaned.push(line);
            continue;
        }
        match parse_cal_line(t) {
            Ok(q) if queries.len() < MAX_QUERIES_PER_REPLY => queries.push(q),
            Ok(_) => rejects.push(format!("一次最多查 {MAX_QUERIES_PER_REPLY} 段，多的沒有查")),
            Err(e) => rejects.push(e),
        }
    }
    while cleaned.last().is_some_and(|l| l.trim().is_empty()) {
        cleaned.pop();
    }
    (cleaned.join("\n"), queries, rejects)
}

/// The reply with any `[KAGE_CAL]` lines removed (single round: a marker in
/// the integrated answer is dropped, not executed).
pub fn strip_cal_markers(text: &str) -> String {
    extract_cal_markers(text).0
}

/// One calendar's events in `[from, to]` (inclusive days), rendered.
pub fn render_calendar_range(
    name: &str,
    holidays: bool,
    events: &[Event],
    from: NaiveDate,
    to: NaiveDate,
    tz: &FixedOffset,
) -> String {
    let start = midnight(from, tz);
    let end = midnight(to + chrono::Duration::days(1), tz);
    let mut picked: Vec<&Event> = events.iter().filter(|e| overlaps(e, start, end, tz)).collect();
    picked.sort_by_key(|e| event_span(e, tz).map(|(s, _)| s));
    let mut s = format!(
        "【{name}】{}～{}（{} 筆）\n",
        day_label(from),
        day_label(to),
        picked.len()
    );
    if picked.is_empty() {
        s.push_str("（沒有）\n");
    }
    for e in picked {
        s.push_str(&if holidays { holiday_line(e) } else { event_line_ref(e, tz) });
        s.push('\n');
    }
    s
}

/// The follow-up that resumes the agent with what it asked for.
pub fn build_query_followup(narrative: &str, results: &str) -> String {
    let narrative = narrative.trim();
    let lead = if narrative.is_empty() {
        String::new()
    } else {
        format!("{narrative}\n\n")
    };
    format!(
        "{lead}[系統：你用 [KAGE_CAL] 查的行事曆如下（kage 剛從 Google 日曆讀取）。請直接整合成給使用者的完整回答；\
         不要再用 [KAGE_CAL]，也不要說「我去查一下」。]\n\n{results}"
    )
}

/// The rules every agent gets in its shared grounding, given the calendars
/// it can see and the reminder setup. Pure, so the wording is testable.
pub fn capability_text(names: &[String], reminders: Option<&crate::config::schema::CalendarRemindersSpec>) -> String {
    // Agents must know kage already reminds, or they book duplicate
    // `[KAGE_SCHEDULE]` reminders for every appointment.
    let remind_line = match reminders {
        Some(r) => format!(
            "- kage 會自動提醒：每晚 {} 在 {} 貼「明天行程」，每個有時間的行程開始前 {} 分鐘再提醒一次。\
             行程本身不用你另外排提醒；但行程之前要先做的事（登錄補助、打電話確認、帶證件、提早出發、測網路），\
             或這兩個時間點不合用時（例如只參加下午場），用 `[KAGE_SCHEDULE: at=…, for=#代號, say=…]` 排在該做的時間。\
             `for=` 把提醒綁到那筆行程：行程改期或刪除時，kage 會請模型判斷這則提醒要不要跟著改，並公告改了什麼。\n",
            r.digest_at, r.post_to, r.before_minutes
        ),
        None => String::new(),
    };
    format!(
        "== 行事曆（由 kage 代管）==\n\
         你每一回合的輸入開頭會有一段「行事曆」：今天起 {ALWAYS_DAYS} 天的行程、{HOLIDAY_AHEAD_DAYS} 天內的國定假日；\
         {FULL_DAYS} 天的完整清單在內容有變時才重給，沒變只給一行摘要。資料是 kage 在你回答前剛從 Google 日曆更新的；\
         更新失敗時會標明資料是幾點的。\n\
         要看其他期間或完整清單：在回覆裡單獨一行寫\n\
         `[KAGE_CAL: 2026-11-01, 2026-11-30]`\n\
         （日期 YYYY-MM-DD；可加 `, cal=<日曆名>` 只看一本；一次最多 {MAX_QUERY_DAYS} 天、{MAX_QUERIES_PER_REPLY} 段）。\
         kage 會在同一輪把結果交給你，你再整合成回答。\n\
         規則：\n\
         - 行事曆只能透過 kage。不要自己呼叫 Google Calendar API、不要讀金鑰或 calendar/ 底下的檔案、\
         不要用任何外掛或連接器碰日曆。\n\
         - 要新增行程：在回覆裡單獨一行寫\n\
         `[KAGE_CAL_ADD: at=2026-10-30 14:00, until=15:30, where=地點, title=標題]`\n\
         （全天用 `date=2026-10-30`，跨天 `date=2026-10-30~2026-11-01`；沒寫 until 就是一小時；\
         可加 `cal=<日曆名>`；title 一定放最後；一次最多 {MAX_ADDS_PER_REPLY} 筆）。kage 會在你的回答下面跳確認鈕，\
         家人按了才會真的寫進 Google 日曆——所以要說「按確認就會加進去」，不要說已經加好。\n\
         - 什麼時候提：使用者說某件有日期的事已經確定（訂好房、約好門診、報名活動、排好出遊），\
         同一則回覆就主動用 [KAGE_CAL_ADD] 提議，不用等他開口；已經在日曆上的不要重複提，不確定就先用 [KAGE_CAL] 查。\
         拍到有日期的單子（回診單、通知單）也一樣：主動提議加日曆，單子上要先做的事（帶證件、空腹、繳費、回條）\
         另用 `[KAGE_SCHEDULE]` 排前置提醒。\n\
         - 要刪除行程：清單裡每筆行程後面的 `#五碼` 是它的代號，在回覆裡單獨一行寫 `[KAGE_CAL_DEL: ref=#代號]`\
         （一次最多 {MAX_DELS_PER_REPLY} 筆；代號不在眼前就先用 [KAGE_CAL] 查）。kage 一樣跳確認鈕，家人按了才會真的刪——\
         要說「按確認就會刪掉」，不要說已經刪了。只刪使用者要刪的那幾筆。\n\
         - 要修改行程：單獨一行寫 `[KAGE_CAL_EDIT: ref=#代號, at=2026-10-30 15:00, until=2026-10-31 11:00, where=地點, title=標題]`，\
         只寫要改的欄位（title 放最後；只改 at= 時長度不變；跨天的結束寫完整日期時間；改成全天用 date=）。\
         一樣要家人按確認。改的是同一筆，綁在上面的提醒會跟著判斷——**不要用刪掉再新增來改**。\n\
         - 星期以行事曆上標的為準，不要自己推算。\n\
         {remind_line}\
         - 你看得到的日曆：{}。\n\n",
        names.join("、")
    )
}


/// Changes must sit still this long before they are checked — editing several
/// events on a phone should be checked once, not mid-edit.
pub const CHECK_SETTLE: chrono::Duration = chrono::Duration::minutes(5);
/// While changes wait to settle, the background loop polls this often.
pub const CHECK_POLL: Duration = Duration::from_secs(60);
/// The reply that means "nothing to say" — nothing is posted.
pub const ALL_CLEAR: &str = "無異常";

/// Events in `new` that are not in `old` (by content), that kage itself did
/// not create. Past ones stay in — an event dropped on last week by mistake is
/// exactly what the check is for (the copy only reaches 7 days back anyway).
pub fn collect_changes(old: &[Event], new: &[Event], kage_email: Option<&str>) -> Vec<Event> {
    new.iter()
        .filter(|e| !old.iter().any(|o| same_content(o, e)))
        .filter(|e| match (kage_email, e.creator.as_deref()) {
            (Some(kage), Some(creator)) => kage != creator,
            _ => true,
        })
        .cloned()
        .collect()
}

/// Have the pending changes sat still long enough?
pub fn settled(last_change_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now - last_change_at >= CHECK_SETTLE
}

/// kage's own checks on one changed event — date arithmetic only, the part a
/// model should never be trusted with. Clues for the checking agent, not
/// verdicts: it decides what is worth saying.
pub fn rule_findings(
    e: &Event,
    others: &[&Event],
    days_off: &[&Event],
    now: DateTime<Utc>,
    tz: &FixedOffset,
) -> Vec<String> {
    let mut out = Vec::new();
    let Some((start, end)) = event_span(e, tz) else {
        out.push("日期或時間讀不懂".to_string());
        return out;
    };
    if !e.all_day {
        if let (Ok(s), Ok(en)) = (
            DateTime::parse_from_rfc3339(&e.start),
            DateTime::parse_from_rfc3339(&e.end),
        ) {
            if en < s {
                out.push("結束時間早於開始時間".to_string());
            }
        }
        let local_start = start.with_timezone(tz);
        let local_end = end.with_timezone(tz);
        if local_start.time() == chrono::NaiveTime::MIN {
            out.push("時間是 00:00，可能沒設時間".to_string());
        } else if local_end.date_naive() > local_start.date_naive()
            && !(local_end.time() == chrono::NaiveTime::MIN
                && local_end.date_naive() == local_start.date_naive() + chrono::Duration::days(1))
        {
            out.push("跨過午夜".to_string());
        }
        if end - start > chrono::Duration::hours(12) {
            out.push("超過 12 小時".to_string());
        }
        for o in others.iter().filter(|o| !o.all_day && !same_content(o, e)) {
            if let Some((os, oe)) = event_span(o, tz) {
                if os < end && start < oe {
                    out.push(format!("和「{}」時間重疊（{}）", o.summary, event_line(o, tz)));
                }
            }
        }
    }
    if end <= now {
        out.push("時間已經過了（可能打錯日期）".to_string());
    }
    for h in days_off.iter().filter(|h| overlaps(h, start, end.max(start + chrono::Duration::minutes(1)), tz)) {
        out.push(format!("落在國定假日：{}", holiday_line(h)));
    }
    if others
        .iter()
        .any(|o| o.summary == e.summary && o.start == e.start && !std::ptr::eq(*o, e) && o.id != e.id)
    {
        out.push("和另一筆同名同時間的行程重複".to_string());
    }
    out
}

/// One changed event, its calendar, and kage's findings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedItem {
    /// Which calendar.
    pub calendar: String,
    /// The event as it is now.
    pub event: Event,
    /// [`rule_findings`] for it.
    pub findings: Vec<String>,
}

/// A settled batch, handed to the check runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeBatch {
    /// Who checks, with which model, and where a problem goes.
    pub check: crate::config::schema::CalendarCheckSpec,
    /// What changed.
    pub items: Vec<ChangedItem>,
}

/// The checking agent's turn. `calendar_block` is its full calendar view (the
/// cron block), so it sees what the change sits next to.
pub fn build_check_prompt(batch: &ChangeBatch, calendar_block: &str, now_line: &str, tz: &FixedOffset) -> String {
    let mut s = format!(
        "{now_line}[日曆變動檢查] 家族的 Google 日曆剛有人新增或修改了下面的行程（不是 kage 寫的）。\
         請對照你知道的家裡安排——輪班、出差、旅行、孩子的作息、已經排好的事——判斷有沒有需要提醒大家的地方。\
         {calendar_block}\n變動的行程：\n"
    );
    for it in &batch.items {
        s.push_str(&format!("- {}（{}）\n", event_line(&it.event, tz), it.calendar));
        for f in &it.findings {
            s.push_str(&format!("  · 程式檢查：{f}\n"));
        }
    }
    s.push_str(&format!(
        "\n只在這些情況提出：和別的事撞時間、和已知的家裡安排衝突、需要提前準備但時間可能不夠、看起來打錯（日期、時間、地點）。\
         「程式檢查」只是線索，由你判斷值不值得講。不要評論這個行程該不該排，不要給一般建議。\n\
         沒有需要提醒的：整個回覆只寫「{ALL_CLEAR}」三個字。\n\
         有：最多三行，用提醒的語氣（「可能沒注意到」，不是「有錯」），寫清楚是哪一筆（日期＋標題）。\
         這則會貼在全家都看得到的 topic：不要寫只有 owner 能看的記憶內容（健康、財務等細節）。\
         不要用任何 [KAGE_*] 標記，不要寫檔或改記憶。\n"
    ));
    s
}

/// Is the checking agent's reply the all-clear (or empty)? Then nothing is
/// posted — the check is silent unless it has something to say.
pub fn is_all_clear(reply: &str) -> bool {
    let t = reply.trim().trim_end_matches(['。', '.', '!', '！']).trim();
    t.is_empty() || t == ALL_CLEAR
}

/// The notice posted when the check found something.
pub fn format_check_notice(reply: &str) -> String {
    format!("📅 日曆剛有變動，可能要注意：\n{}", reply.trim())
}

/// Runs a settled batch — set by the daemon, which owns the dispatcher and
/// the Telegram sender (see `CronScheduler::run_calendar_check`).
pub type CheckRunner = std::sync::Arc<
    dyn Fn(ChangeBatch) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

static CHECK_RUNNER: OnceLock<CheckRunner> = OnceLock::new();

/// Register the runner for settled change batches (once, at startup).
pub fn set_check_runner(runner: CheckRunner) {
    if CHECK_RUNNER.set(runner).is_err() {
        warn!(target: "kage::calendar", "check runner already set — ignoring a second one");
    }
}

#[derive(Debug, Default)]
struct Pending {
    items: Vec<(String, Event)>,
    last_change_at: Option<DateTime<Utc>>,
}


/// A reminder whose moment passed while kage was down is still sent this long
/// afterwards (if the event has not started yet); older ones are dropped.
pub const REMINDER_GRACE: chrono::Duration = chrono::Duration::minutes(30);
/// Shortest sleep between background passes.
const MIN_WAIT: Duration = Duration::from_secs(5);

/// One reminder's identity: the event and its start. A moved event gets a new
/// key, so it is reminded at its new time.
pub fn reminder_key(e: &Event) -> String {
    format!("{}|{}", e.id.as_deref().unwrap_or(&e.summary), e.start)
}

/// Timed events whose reminder is due at `now`: `before` ahead of the start
/// has arrived (at most [`REMINDER_GRACE`] ago), the event has not started,
/// and it has not been reminded already.
pub fn due_reminders<'a>(
    events: &[&'a Event],
    before: chrono::Duration,
    now: DateTime<Utc>,
    reminded: &std::collections::HashSet<String>,
    tz: &FixedOffset,
) -> Vec<&'a Event> {
    events
        .iter()
        .copied()
        .filter(|e| !e.all_day)
        .filter(|e| {
            let Some((start, _)) = event_span(e, tz) else { return false };
            let at = start - before;
            at <= now && now - at <= REMINDER_GRACE && start > now && !reminded.contains(&reminder_key(e))
        })
        .collect()
}

/// The next reminder moment strictly after `now` — the loop sleeps until it.
pub fn next_reminder_at(
    events: &[&Event],
    before: chrono::Duration,
    now: DateTime<Utc>,
    reminded: &std::collections::HashSet<String>,
    tz: &FixedOffset,
) -> Option<DateTime<Utc>> {
    events
        .iter()
        .filter(|e| !e.all_day && !reminded.contains(&reminder_key(e)))
        .filter_map(|e| event_span(e, tz).map(|(s, _)| s - before))
        .filter(|at| *at > now)
        .min()
}

/// A plain-text (`say=`) reminder an agent booked itself and tied to an
/// event with `for=#代號`, as the calendar sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentReminder {
    /// Google id of the event it is tied to.
    pub event_id: String,
    /// When it fires (or fired).
    pub at: DateTime<Utc>,
}

pub const SAME_NOTICE_WITHIN: chrono::Duration = chrono::Duration::minutes(90);

/// Keys of the events whose before-start reminder is already covered by an
/// agent's own reminder tied to the same event within [`SAME_NOTICE_WITHIN`]
/// of it — kage does not send its own for those.
pub fn covered_keys(
    events: &[&Event],
    before: chrono::Duration,
    agent: &[AgentReminder],
    tz: &FixedOffset,
) -> std::collections::HashSet<String> {
    events
        .iter()
        .filter(|e| !e.all_day)
        .filter(|e| {
            let (Some(id), Some((start, _))) = (e.id.as_deref(), event_span(e, tz)) else { return false };
            let ours = start - before;
            agent.iter().any(|a| a.event_id == id && (a.at - ours).abs() <= SAME_NOTICE_WITHIN)
        })
        .map(|e| reminder_key(e))
        .collect()
}

/// Lists the agents' own event-tied reminders — set by the daemon (see
/// `CronScheduler::agent_reminders`).
pub type CoverLister = std::sync::Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<AgentReminder>> + Send>> + Send + Sync,
>;

static COVER_LISTER: OnceLock<CoverLister> = OnceLock::new();
/// The last list [`run_reminders`] fetched, for the synchronous `/joblist` view.
static LAST_COVERS: Mutex<Vec<AgentReminder>> = Mutex::new(Vec::new());

/// Hand the calendar the agents' tied reminders as they are right now — the
/// `/joblist` view calls this with the job list it already holds, so what it
/// lists matches what will be sent (codex review #358).
pub fn note_agent_reminders(list: Vec<AgentReminder>) {
    *LAST_COVERS.lock().unwrap_or_else(|p| p.into_inner()) = list;
}

/// Register the lister (once, at startup).
pub fn set_cover_lister(lister: CoverLister) {
    if COVER_LISTER.set(lister).is_err() {
        warn!(target: "kage::calendar", "cover lister already set — ignoring a second one");
    }
}

/// 「⏰ 1 小時後：…」. The time left is measured, not assumed, so a reminder
/// sent late (after a restart) still tells the truth.
pub fn reminder_text(e: &Event, now: DateTime<Utc>, tz: &FixedOffset) -> String {
    let left = event_span(e, tz)
        .map(|(s, _)| (((s - now).num_seconds() + 30) / 60).max(0))
        .unwrap_or(0);
    let when = match (left / 60, left % 60) {
        (0, m) => format!("{m} 分鐘後"),
        (h, 0) => format!("{h} 小時後"),
        (h, m) => format!("{h} 小時 {m} 分鐘後"),
    };
    format!("⏰ {when}：{}", event_line(e, tz))
}

/// Is the evening digest due: `digest_at` has passed today and it was not
/// posted today.
pub fn digest_due(now: DateTime<Utc>, digest_at: chrono::NaiveTime, last: Option<NaiveDate>, tz: &FixedOffset) -> bool {
    let local = now.with_timezone(tz);
    local.time() >= digest_at && last != Some(local.date_naive())
}

/// The next digest moment after `now`.
pub fn next_digest_at(now: DateTime<Utc>, digest_at: chrono::NaiveTime, last: Option<NaiveDate>, tz: &FixedOffset) -> DateTime<Utc> {
    let today = now.with_timezone(tz).date_naive();
    let at = |d: NaiveDate| {
        tz.from_local_datetime(&d.and_time(digest_at))
            .single()
            .expect("fixed offset has no gaps")
            .with_timezone(&Utc)
    };
    let tonight = at(today);
    if tonight > now && last != Some(today) {
        tonight
    } else {
        at(today + chrono::Duration::days(1))
    }
}

/// An event's time without its date — the digest's header carries the date.
fn time_part(e: &Event, tz: &FixedOffset) -> String {
    let place = e
        .location
        .as_deref()
        .map(|l| format!(" @{l}"))
        .unwrap_or_default();
    if e.all_day {
        let start = NaiveDate::parse_from_str(&e.start, "%Y-%m-%d");
        let end = NaiveDate::parse_from_str(&e.end, "%Y-%m-%d");
        return match (start, end) {
            (Ok(s), Ok(en)) if en > s + chrono::Duration::days(1) => format!(
                "全天 {}（{}～{}）{place}",
                e.summary,
                day_label(s),
                day_label(en - chrono::Duration::days(1))
            ),
            _ => format!("全天 {}{place}", e.summary),
        };
    }
    match (
        DateTime::parse_from_rfc3339(&e.start).map(|t| t.with_timezone(tz)),
        DateTime::parse_from_rfc3339(&e.end).map(|t| t.with_timezone(tz)),
    ) {
        (Ok(s), Ok(en)) if en.date_naive() == s.date_naive() => {
            format!("{}–{} {}{place}", s.format("%H:%M"), en.format("%H:%M"), e.summary)
        }
        (Ok(s), Ok(en)) => format!(
            "{}–{}{} {}{place}",
            s.format("%H:%M"),
            day_label(en.date_naive()),
            en.format("%H:%M"),
            e.summary
        ),
        _ => event_line(e, tz),
    }
}

pub fn digest_part(e: &Event, start: DateTime<Utc>, end: DateTime<Utc>, tz: &FixedOffset) -> Option<String> {
    let Some((s, en)) = event_span(e, tz) else { return Some(time_part(e, tz)) };
    if s >= start {
        return Some(time_part(e, tz));
    }
    if en > end {
        return None;
    }
    let place = e.location.as_deref().map(|l| format!(" @{l}")).unwrap_or_default();
    if e.all_day {
        return Some(format!("全天 {}（最後一天）{place}", e.summary));
    }
    Some(format!("{} 結束：{}{place}", en.with_timezone(tz).format("%H:%M"), e.summary))
}

/// 「🗓 明天 10/24（六）的行程」 — `None` when tomorrow has no events (a day off
/// alone is not worth a message; it shows in every turn's block anyway).
pub fn digest_text(
    calendars: &[&CalendarCache],
    holidays: &[&CalendarCache],
    now: DateTime<Utc>,
    tz: &FixedOffset,
) -> Option<String> {
    let start = day_start(now, tz, 1);
    let end = day_start(now, tz, 2);
    let label = calendars.len() > 1;
    let mut lines: Vec<(Option<DateTime<Utc>>, String)> = Vec::new();
    for c in calendars {
        for e in c.events.iter().filter(|e| overlaps(e, start, end, tz)) {
            let Some(part) = digest_part(e, start, end, tz) else { continue };
            let line = if label { format!("［{}］{part}", c.name) } else { part };
            lines.push((event_span(e, tz).map(|(s, _)| s), line));
        }
    }
    if lines.is_empty() {
        return None;
    }
    lines.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let date = start.with_timezone(tz).date_naive();
    let mut s = format!("🗓 明天 {}的行程：\n", day_label(date));
    for (_, l) in &lines {
        s.push_str(&format!("- {l}\n"));
    }
    let off: Vec<&str> = holidays
        .iter()
        .flat_map(|c| c.events.iter())
        .filter(|e| e.day_off && overlaps(e, start, end, tz))
        .map(|e| e.summary.as_str())
        .collect();
    if !off.is_empty() {
        s.push_str(&format!("（明天放假：{}）\n", off.join("、")));
    }
    Some(s)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    /// When it goes out (UTC); `now` for one that is due and goes on the next pass.
    pub at: DateTime<Utc>,
    /// What it is about, in one line.
    pub what: String,
}

/// Pure: the notices kage will post in the next `days` days — by the same
/// rules [`run_reminders`] applies (a timed event not yet reminded and not
/// yet started, `before` ahead of it; an evening digest whenever tomorrow
/// has events, unless tonight's already went out), so the list cannot promise
/// a notice that will not come.
#[allow(clippy::too_many_arguments)]
pub fn planned_from(
    cals: &[&CalendarCache],
    hols: &[&CalendarCache],
    before: chrono::Duration,
    digest_at: chrono::NaiveTime,
    reminded: &std::collections::HashSet<String>,
    digest_last: Option<NaiveDate>,
    now: DateTime<Utc>,
    days: i64,
    tz: &FixedOffset,
) -> Vec<Planned> {
    let horizon = now + chrono::Duration::days(days);
    let mut out = Vec::new();
    for e in cals.iter().flat_map(|c| c.events.iter()) {
        if e.all_day || reminded.contains(&reminder_key(e)) {
            continue;
        }
        let Some((start, _)) = event_span(e, tz) else { continue };
        let at = start - before;
        if start > now && at <= horizon && now - at <= REMINDER_GRACE {
            out.push(Planned { at: at.max(now), what: format!("開始前提醒：{}", event_line(e, tz)) });
        }
    }
    let today = now.with_timezone(tz).date_naive();
    for d in 0..=days {
        if d == 0 && digest_last == Some(today) {
            continue;
        }
        let date = today + chrono::Duration::days(d);
        let moment = tz
            .from_local_datetime(&date.and_time(digest_at))
            .single()
            .expect("fixed offset has no gaps")
            .with_timezone(&Utc);
        if moment > horizon {
            break;
        }
        if let Some(text) = digest_text(cals, hols, moment, tz) {
            let items = text.lines().filter(|l| l.starts_with("- ")).count();
            let head = text.lines().next().unwrap_or_default().trim_start_matches("🗓 ").trim_end_matches('：');
            out.push(Planned { at: moment.max(now), what: format!("{head}（{items} 筆）") });
        }
    }
    out.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.what.cmp(&b.what)));
    out
}

/// The notices kage will post in the next `days` days, from its live copies;
/// `None` when reminders are not configured.
pub fn planned_notices(now: DateTime<Utc>, days: i64) -> Option<Vec<Planned>> {
    let rt = RUNTIME.get()?;
    let spec = rt.reminders.clone()?;
    let tz = crate::cron::taipei_offset();
    let (cals, hols) = all_copies(rt);
    let (mut reminded, last) = {
        let st = rt.remind.lock().unwrap_or_else(|p| p.into_inner());
        let keys: std::collections::HashSet<String> = st.reminded.iter().map(|(k, _)| k.clone()).collect();
        (keys, st.digest_last)
    };
    // Ones an agent's own reminder covers will not go out — do not list them
    // (the list is the caller's fresh one, see [`note_agent_reminders`]).
    let events: Vec<&Event> = cals.iter().flat_map(|c| c.events.iter()).collect();
    let agent = LAST_COVERS.lock().unwrap_or_else(|p| p.into_inner()).clone();
    reminded.extend(covered_keys(&events, chrono::Duration::minutes(spec.before_minutes), &agent, &tz));
    let cal_refs: Vec<&CalendarCache> = cals.iter().collect();
    let hol_refs: Vec<&CalendarCache> = hols.iter().collect();
    Some(planned_from(
        &cal_refs,
        &hol_refs,
        chrono::Duration::minutes(spec.before_minutes),
        digest_time(&spec),
        &reminded,
        last,
        now,
        days,
        &tz,
    ))
}

/// What has been reminded and when the digest last went out — kept on disk
/// so a restart neither repeats nor forgets.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemindState {
    /// `(reminder key, event start)`; pruned a day after the start.
    #[serde(default)]
    pub reminded: Vec<(String, DateTime<Utc>)>,
    /// Taipei date of the last digest.
    #[serde(default)]
    pub digest_last: Option<NaiveDate>,
}

impl RemindState {
    /// Forget reminders for events that started more than a day ago.
    pub fn prune(&mut self, now: DateTime<Utc>) {
        self.reminded.retain(|(_, start)| *start > now - chrono::Duration::days(1));
    }
}

/// `<data_dir>/calendar/reminders-state.json`.
pub fn remind_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("calendar").join("reminders-state.json")
}

/// Posts reminder text into an agent's topic — set by the daemon (see
/// `CronScheduler::post_notice`).
pub type NotifyRunner = std::sync::Arc<
    dyn Fn(String, String) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

static NOTIFY_RUNNER: OnceLock<NotifyRunner> = OnceLock::new();

/// Register the poster for reminders and digests (once, at startup).
pub fn set_notify_runner(runner: NotifyRunner) {
    if NOTIFY_RUNNER.set(runner).is_err() {
        warn!(target: "kage::calendar", "notify runner already set — ignoring a second one");
    }
}

fn all_copies(rt: &Runtime) -> (Vec<CalendarCache>, Vec<CalendarCache>) {
    let caches = rt.caches.read().unwrap_or_else(|p| p.into_inner());
    let mut cals = Vec::new();
    let mut hols = Vec::new();
    for spec in &rt.specs {
        if let Some(c) = caches.get(&spec.name) {
            if spec.holidays {
                hols.push(c.clone());
            } else {
                cals.push(c.clone());
            }
        }
    }
    (cals, hols)
}

fn digest_time(spec: &crate::config::schema::CalendarRemindersSpec) -> chrono::NaiveTime {
    chrono::NaiveTime::parse_from_str(&spec.digest_at, "%H:%M")
        .unwrap_or_else(|_| chrono::NaiveTime::from_hms_opt(21, 0, 0).expect("valid"))
}

/// Post whatever is due now: reminders that came due and, once a day, the
/// digest. State is updated before posting — a reminder is sent at most once
/// even if posting fails.
pub async fn run_reminders(now: DateTime<Utc>) {
    let Some(rt) = RUNTIME.get() else { return };
    let Some(spec) = rt.reminders.clone() else { return };
    let tz = crate::cron::taipei_offset();
    let before = chrono::Duration::minutes(spec.before_minutes);
    let (cals, hols) = all_copies(rt);
    let events: Vec<&Event> = cals.iter().flat_map(|c| c.events.iter()).collect();
    let agent = match COVER_LISTER.get() {
        Some(list) => list().await,
        None => Vec::new(),
    };
    let covered = covered_keys(&events, before, &agent, &tz);
    *LAST_COVERS.lock().unwrap_or_else(|p| p.into_inner()) = agent;
    let mut posts: Vec<String> = Vec::new();
    let snapshot = {
        let mut st = rt.remind.lock().unwrap_or_else(|p| p.into_inner());
        let reminded: std::collections::HashSet<String> = st.reminded.iter().map(|(k, _)| k.clone()).collect();
        for e in due_reminders(&events, before, now, &reminded, &tz) {
            // Recorded as reminded either way, so the decision is made once.
            if covered.contains(&reminder_key(e)) {
                info!(target: "kage::calendar", event = %e.summary, "before-start reminder skipped — an agent's own reminder covers it");
            } else {
                posts.push(reminder_text(e, now, &tz));
            }
            if let Some((start, _)) = event_span(e, &tz) {
                st.reminded.push((reminder_key(e), start));
            }
        }
        if digest_due(now, digest_time(&spec), st.digest_last, &tz) {
            st.digest_last = Some(now.with_timezone(&tz).date_naive());
            let cal_refs: Vec<&CalendarCache> = cals.iter().collect();
            let hol_refs: Vec<&CalendarCache> = hols.iter().collect();
            if let Some(text) = digest_text(&cal_refs, &hol_refs, now, &tz) {
                posts.push(text);
            }
        }
        st.prune(now);
        st.clone()
    };
    if posts.is_empty() {
        return;
    }
    if let Ok(body) = serde_json::to_string_pretty(&snapshot) {
        let path = remind_state_path(&rt.data_dir);
        let tmp = path.with_extension("json.tmp");
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, &path)).is_err() {
            warn!(target: "kage::calendar", "reminder state not written");
        }
    }
    for text in posts {
        match NOTIFY_RUNNER.get() {
            Some(run) => run(spec.post_to.clone(), text).await,
            None => warn!(target: "kage::calendar", "reminder due but no notify runner is set"),
        }
    }
}

/// When the background loop must be awake next for a reminder or the digest.
fn next_wake(rt: &Runtime, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let spec = rt.reminders.as_ref()?;
    let tz = crate::cron::taipei_offset();
    let (cals, _) = all_copies(rt);
    let events: Vec<&Event> = cals.iter().flat_map(|c| c.events.iter()).collect();
    let st = rt.remind.lock().unwrap_or_else(|p| p.into_inner());
    let reminded: std::collections::HashSet<String> = st.reminded.iter().map(|(k, _)| k.clone()).collect();
    let reminder = next_reminder_at(&events, chrono::Duration::minutes(spec.before_minutes), now, &reminded, &tz);
    let digest = next_digest_at(now, digest_time(spec), st.digest_last, &tz);
    Some(reminder.map_or(digest, |r| r.min(digest)))
}


/// Most `[KAGE_CAL_ADD]` proposals honoured per reply.
pub const MAX_ADDS_PER_REPLY: usize = 3;
/// Proposals are kept this long, answered or not.
pub const PROPOSAL_KEEP: chrono::Duration = chrono::Duration::days(7);

/// One parsed `[KAGE_CAL_ADD: …]`: the event to add and, optionally, which
/// calendar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddRequest {
    /// Calendar name asked for; `None` = the agent's first ordinary calendar.
    pub cal: Option<String>,
    /// The event, in Google's shapes (RFC 3339 with +08:00, or dates with an
    /// exclusive end).
    pub event: Event,
}

fn parse_local_datetime(s: &str, tz: &FixedOffset) -> Option<DateTime<FixedOffset>> {
    let s = s.trim();
    ["%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M", "%Y/%m/%d %H:%M"]
        .iter()
        .find_map(|f| chrono::NaiveDateTime::parse_from_str(s, f).ok())
        .and_then(|n| tz.from_local_datetime(&n).single())
}

fn parse_add_line(line: &str, tz: &FixedOffset) -> Result<AddRequest, String> {
    let inner = line
        .strip_prefix("[KAGE_CAL_ADD:")
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or("")
        .trim();
    let usage = "要寫成 [KAGE_CAL_ADD: at=2026-10-30 14:00, until=15:30, where=地點, title=標題]";
    let pos = inner.find("title=").ok_or_else(|| format!("少了 title=（{usage}）"))?;
    let title = inner[pos + "title=".len()..].trim().trim_matches('"').trim().to_string();
    if title.is_empty() {
        return Err(format!("title 是空的（{usage}）"));
    }
    if title.chars().count() > 100 {
        return Err("title 太長（最多 100 字）".to_string());
    }
    let (mut at, mut until, mut date, mut place, mut cal) = (None, None, None, None, None);
    for part in inner[..pos].split([',', '，']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((k, v)) = part.split_once('=') else {
            return Err(format!("看不懂 {part:?}（{usage}）"));
        };
        let v = v.trim().trim_matches('"').trim().to_string();
        match k.trim() {
            "at" => at = Some(v),
            "until" => until = Some(v),
            "date" => date = Some(v),
            "where" => place = Some(v).filter(|v| !v.is_empty()),
            "cal" => cal = Some(v).filter(|v| !v.is_empty()),
            other => return Err(format!("不認得 {other}=（只有 at、until、date、where、cal、title）")),
        }
    }
    let event = match (at, date) {
        (Some(_), Some(_)) => return Err("at= 和 date= 只能擇一（有時間用 at，全天用 date）".to_string()),
        (None, None) => return Err(format!("少了時間：at=（有時間）或 date=（全天）（{usage}）")),
        (Some(at), None) => {
            let start = parse_local_datetime(&at, tz).ok_or_else(|| format!("看不懂 at={at}（用 YYYY-MM-DD HH:MM）"))?;
            let end = match until {
                None => start + chrono::Duration::hours(1),
                Some(u) => match chrono::NaiveTime::parse_from_str(u.trim(), "%H:%M") {
                    Ok(t) => tz
                        .from_local_datetime(&start.date_naive().and_time(t))
                        .single()
                        .ok_or_else(|| format!("看不懂 until={u}"))?,
                    Err(_) => parse_local_datetime(&u, tz).ok_or_else(|| format!("看不懂 until={u}（用 HH:MM）"))?,
                },
            };
            if end <= start {
                return Err("結束時間要晚於開始時間".to_string());
            }
            Event {
                start: start.to_rfc3339(),
                end: end.to_rfc3339(),
                all_day: false,
                summary: title,
                location: place,
                day_off: false,
                id: None,
                creator: None,
            }
        }
        (None, Some(d)) => {
            let (a, b) = match d.split_once(['~', '～']) {
                Some((a, b)) => (a.trim().to_string(), b.trim().to_string()),
                None => (d.trim().to_string(), d.trim().to_string()),
            };
            let first = parse_date(&a).ok_or_else(|| format!("看不懂 date={d}（用 YYYY-MM-DD）"))?;
            let last = parse_date(&b).ok_or_else(|| format!("看不懂 date={d}（用 YYYY-MM-DD）"))?;
            if last < first {
                return Err("結束日早於開始日".to_string());
            }
            Event {
                start: first.format("%Y-%m-%d").to_string(),
                end: (last + chrono::Duration::days(1)).format("%Y-%m-%d").to_string(),
                all_day: true,
                summary: title,
                location: place,
                day_off: false,
                id: None,
                creator: None,
            }
        }
    };
    Ok(AddRequest { cal, event })
}

/// Strip `[KAGE_CAL_ADD: …]` lines: cleaned text, parsed requests (at most
/// [`MAX_ADDS_PER_REPLY`]), and reasons for refusals. Whole lines only.
pub fn extract_add_markers(text: &str, tz: &FixedOffset) -> (String, Vec<AddRequest>, Vec<String>) {
    let mut cleaned: Vec<&str> = Vec::new();
    let mut adds = Vec::new();
    let mut rejects = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if !(t.starts_with("[KAGE_CAL_ADD:") && t.ends_with(']')) {
            cleaned.push(line);
            continue;
        }
        match parse_add_line(t, tz) {
            Ok(a) if adds.len() < MAX_ADDS_PER_REPLY => adds.push(a),
            Ok(_) => rejects.push(format!("一次最多 {MAX_ADDS_PER_REPLY} 筆，多的沒有提出")),
            Err(e) => rejects.push(e),
        }
    }
    while cleaned.last().is_some_and(|l| l.trim().is_empty()) {
        cleaned.pop();
    }
    (cleaned.join("\n"), adds, rejects)
}

/// Most `[KAGE_CAL_DEL]` proposals honoured per reply.
pub const MAX_DELS_PER_REPLY: usize = 3;

/// One parsed `[KAGE_CAL_DEL: ref=#code]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelRequest {
    /// The event's code, without the `#`.
    pub code: String,
}

fn parse_del_line(line: &str) -> Result<DelRequest, String> {
    let inner = line
        .strip_prefix("[KAGE_CAL_DEL:")
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or("")
        .trim();
    let code = inner
        .strip_prefix("ref=")
        .map(|c| c.trim().trim_start_matches('#').trim().to_ascii_lowercase())
        .ok_or_else(|| "刪除要寫成 ref=#代號".to_string())?;
    if code.len() != REF_LEN || !code.bytes().all(|b| REF_ALPHABET.contains(&b)) {
        return Err(format!("「{code}」不是行程代號（行事曆清單每筆後面的 # 加五碼）"));
    }
    Ok(DelRequest { code })
}

/// Strip `[KAGE_CAL_DEL: …]` lines: cleaned text, parsed requests (at most
/// [`MAX_DELS_PER_REPLY`]), and reasons for refusals. Whole lines only.
pub fn extract_del_markers(text: &str) -> (String, Vec<DelRequest>, Vec<String>) {
    let mut cleaned: Vec<&str> = Vec::new();
    let mut dels = Vec::new();
    let mut rejects = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if !(t.starts_with("[KAGE_CAL_DEL:") && t.ends_with(']')) {
            cleaned.push(line);
            continue;
        }
        match parse_del_line(t) {
            Ok(d) if dels.len() < MAX_DELS_PER_REPLY => dels.push(d),
            Ok(_) => rejects.push(format!("一次最多刪 {MAX_DELS_PER_REPLY} 筆，多的沒有提出")),
            Err(e) => rejects.push(e),
        }
    }
    while cleaned.last().is_some_and(|l| l.trim().is_empty()) {
        cleaned.pop();
    }
    (cleaned.join("\n"), dels, rejects)
}

/// Most `[KAGE_CAL_EDIT]` proposals honoured per reply.
pub const MAX_EDITS_PER_REPLY: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EditRequest {
    /// The event's code, without the `#`.
    pub code: String,
    /// New start (`YYYY-MM-DD HH:MM`); the length is kept unless `until` is given.
    pub at: Option<String>,
    /// New end: `HH:MM` on the start's day, or a full date and time.
    pub until: Option<String>,
    /// Make it all-day: `YYYY-MM-DD` or `YYYY-MM-DD~YYYY-MM-DD`.
    pub date: Option<String>,
    /// New place.
    pub place: Option<String>,
    /// New title (always last, may contain commas).
    pub title: Option<String>,
}

fn parse_edit_line(line: &str) -> Result<EditRequest, String> {
    let inner = line
        .strip_prefix("[KAGE_CAL_EDIT:")
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or("")
        .trim();
    let usage = "要寫成 [KAGE_CAL_EDIT: ref=#代號, at=2026-10-30 15:00, until=2026-10-31 11:00, where=地點, title=標題]，只寫要改的";
    let (head, title) = match inner.find("title=") {
        Some(pos) => {
            let t = inner[pos + "title=".len()..].trim().trim_matches('"').trim().to_string();
            if t.is_empty() {
                return Err(format!("title 是空的（{usage}）"));
            }
            if t.chars().count() > 100 {
                return Err("title 太長（最多 100 字）".to_string());
            }
            (&inner[..pos], Some(t))
        }
        None => (inner, None),
    };
    let mut req = EditRequest { title, ..Default::default() };
    for part in head.split([',', '，']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((k, v)) = part.split_once('=') else {
            return Err(format!("看不懂 {part:?}（{usage}）"));
        };
        let v = v.trim().trim_matches('"').trim().to_string();
        match k.trim() {
            "ref" => req.code = v.trim_start_matches('#').trim().to_ascii_lowercase(),
            "at" => req.at = Some(v),
            "until" => req.until = Some(v),
            "date" => req.date = Some(v),
            "where" => req.place = Some(v),
            other => return Err(format!("不認得 {other}=（只有 ref、at、until、date、where、title）")),
        }
    }
    if req.code.len() != REF_LEN || !req.code.bytes().all(|b| REF_ALPHABET.contains(&b)) {
        return Err(format!("修改要寫 ref=#代號（行事曆清單每筆後面的 # 加五碼）（{usage}）"));
    }
    if req.at.is_none() && req.until.is_none() && req.date.is_none() && req.place.is_none() && req.title.is_none() {
        return Err(format!("沒有要改的內容（{usage}）"));
    }
    if req.date.is_some() && (req.at.is_some() || req.until.is_some()) {
        return Err("date=（改成全天）和 at=／until= 只能擇一".to_string());
    }
    Ok(req)
}

/// Strip `[KAGE_CAL_EDIT: …]` lines: cleaned text, parsed requests (at most
/// [`MAX_EDITS_PER_REPLY`]), and reasons for refusals. Whole lines only.
pub fn extract_edit_markers(text: &str) -> (String, Vec<EditRequest>, Vec<String>) {
    let mut cleaned: Vec<&str> = Vec::new();
    let mut edits = Vec::new();
    let mut rejects = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if !(t.starts_with("[KAGE_CAL_EDIT:") && t.ends_with(']')) {
            cleaned.push(line);
            continue;
        }
        match parse_edit_line(t) {
            Ok(e) if edits.len() < MAX_EDITS_PER_REPLY => edits.push(e),
            Ok(_) => rejects.push(format!("一次最多改 {MAX_EDITS_PER_REPLY} 筆，多的沒有提出")),
            Err(e) => rejects.push(e),
        }
    }
    while cleaned.last().is_some_and(|l| l.trim().is_empty()) {
        cleaned.pop();
    }
    (cleaned.join("\n"), edits, rejects)
}

/// Pure: `before` with `req` applied — same id, same creator. Moving the start
/// keeps the length; `until` as `HH:MM` lands on the start's day, a stay that
/// ends another day needs the full date and time.
pub fn apply_edit(before: &Event, req: &EditRequest, tz: &FixedOffset) -> Result<Event, String> {
    let mut e = before.clone();
    if let Some(d) = &req.date {
        let (a, b) = match d.split_once(['~', '～']) {
            Some((a, b)) => (a.trim().to_string(), b.trim().to_string()),
            None => (d.trim().to_string(), d.trim().to_string()),
        };
        let first = parse_date(&a).ok_or_else(|| format!("看不懂 date={d}（用 YYYY-MM-DD）"))?;
        let last = parse_date(&b).ok_or_else(|| format!("看不懂 date={d}（用 YYYY-MM-DD）"))?;
        if last < first {
            return Err("結束日早於開始日".to_string());
        }
        e.all_day = true;
        e.start = first.format("%Y-%m-%d").to_string();
        e.end = (last + chrono::Duration::days(1)).format("%Y-%m-%d").to_string();
    } else if req.at.is_some() || req.until.is_some() {
        let old = event_span(before, tz);
        let start = match &req.at {
            Some(at) => parse_local_datetime(at, tz).ok_or_else(|| format!("看不懂 at={at}（用 YYYY-MM-DD HH:MM）"))?,
            None => match (before.all_day, old) {
                (false, Some((s, _))) => s.with_timezone(tz),
                _ => return Err("全天行程要改成有時間的，請寫 at=".to_string()),
            },
        };
        let end = match &req.until {
            Some(u) => match chrono::NaiveTime::parse_from_str(u.trim(), "%H:%M") {
                Ok(t) => tz
                    .from_local_datetime(&start.date_naive().and_time(t))
                    .single()
                    .ok_or_else(|| format!("看不懂 until={u}"))?,
                Err(_) => parse_local_datetime(u, tz).ok_or_else(|| format!("看不懂 until={u}（HH:MM，或跨天寫 YYYY-MM-DD HH:MM）"))?,
            },
            None => {
                let length = match (before.all_day, old) {
                    (false, Some((s, en))) => en - s,
                    _ => chrono::Duration::hours(1),
                };
                start + length
            }
        };
        if end <= start {
            return Err("結束時間要晚於開始時間（跨天請寫完整日期時間）".to_string());
        }
        e.all_day = false;
        e.start = start.to_rfc3339();
        e.end = end.to_rfc3339();
    }
    if let Some(p) = &req.place {
        e.location = Some(p.clone()).filter(|p| !p.is_empty());
    }
    if let Some(t) = &req.title {
        e.summary = t.clone();
    }
    if same_content(&e, before) {
        return Err("改完跟原本一樣，沒有提出".to_string());
    }
    Ok(e)
}

/// Google's patch body for turning `before` into `after`. Explicit nulls
/// clear the other time form, so timed ⇄ all-day switches cleanly. Pure.
pub fn patch_body(before: &Event, after: &Event) -> serde_json::Value {
    let mut body = serde_json::json!({ "summary": after.summary });
    match (&after.location, &before.location) {
        (Some(l), _) => body["location"] = serde_json::Value::String(l.clone()),
        (None, Some(_)) => body["location"] = serde_json::Value::String(String::new()),
        (None, None) => {}
    }
    if after.all_day {
        body["start"] = serde_json::json!({ "date": after.start, "dateTime": null });
        body["end"] = serde_json::json!({ "date": after.end, "dateTime": null });
    } else {
        body["start"] = serde_json::json!({ "dateTime": after.start, "timeZone": "Asia/Taipei", "date": null });
        body["end"] = serde_json::json!({ "dateTime": after.end, "timeZone": "Asia/Taipei", "date": null });
    }
    body
}

/// Pure: the one event whose code is `code`, among `(calendar name, events)`
/// — never matched by title. None or more than one is refused.
pub fn resolve_ref<'a>(code: &str, calendars: &'a [(String, Vec<Event>)]) -> Result<(&'a str, &'a Event), String> {
    let hits: Vec<(&str, &Event)> = calendars
        .iter()
        .flat_map(|(name, events)| events.iter().map(move |e| (name.as_str(), e)))
        .filter(|(_, e)| e.id.as_deref().is_some_and(|id| event_ref(id) == code))
        .collect();
    match hits.as_slice() {
        [one] => Ok(*one),
        [] => Err(format!("找不到 #{code}（可能已經刪掉，或不在 kage 的副本裡：過去 7 天到未來 180 天）")),
        _ => Err(format!("#{code} 對到不只一筆，請改在 Google 日曆操作")),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventLink {
    /// Calendar name.
    pub calendar: String,
    /// Google's event id.
    pub event_id: String,
    /// The event's start as last seen (Google's shape).
    pub start: String,
    /// Its end as last seen.
    pub end: String,
    /// Whether it was all-day.
    #[serde(default)]
    pub all_day: bool,
    /// Its title as last seen, for the notices.
    pub summary: String,
}

impl EventLink {
    /// A link to `e` on `calendar`; `None` when the event has no Google id.
    pub fn to(calendar: &str, e: &Event) -> Option<Self> {
        Some(Self {
            calendar: calendar.to_string(),
            event_id: e.id.clone()?,
            start: e.start.clone(),
            end: e.end.clone(),
            all_day: e.all_day,
            summary: e.summary.clone(),
        })
    }

    /// The event as the link remembers it (for rendering).
    pub fn as_event(&self) -> Event {
        Event {
            start: self.start.clone(),
            end: self.end.clone(),
            all_day: self.all_day,
            summary: self.summary.clone(),
            location: None,
            day_off: false,
            id: Some(self.event_id.clone()),
            creator: None,
        }
    }
}

/// Where a linked event stands now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkState {
    /// Still there, same time.
    Same,
    /// Still there, at another time (or retitled — only the time matters).
    Moved(Event),
    /// Gone from a copy whose window covers it.
    Gone,
    /// Cannot tell: no successful fetch yet, or the event lies outside the copy.
    Unknown,
}

/// Pure: how `link` stands in `cache`.
pub fn link_state(link: &EventLink, cache: &CalendarCache, tz: &FixedOffset) -> LinkState {
    if cache.synced_at.is_none() {
        return LinkState::Unknown;
    }
    if let Some(e) = cache.events.iter().find(|e| e.id.as_deref() == Some(link.event_id.as_str())) {
        return if e.start == link.start && e.end == link.end && e.all_day == link.all_day {
            LinkState::Same
        } else {
            LinkState::Moved(e.clone())
        };
    }
    let covered = match (event_span(&link.as_event(), tz), cache.window_from, cache.window_to) {
        (Some((start, _)), Some(from), Some(to)) => start >= from && start < to,
        _ => false,
    };
    if covered { LinkState::Gone } else { LinkState::Unknown }
}

/// The event behind `code`, as a link — searched in every ordinary calendar's
/// copy (the code came from an agent's own block, so it names one it saw).
pub fn link_for_code(code: &str) -> Result<EventLink, String> {
    let Some(rt) = RUNTIME.get() else { return Err("這個 kage 沒有設定日曆".to_string()) };
    let calendars: Vec<(String, Vec<Event>)> = {
        let caches = rt.caches.read().unwrap_or_else(|p| p.into_inner());
        rt.specs
            .iter()
            .filter(|s| !s.holidays)
            .filter_map(|s| caches.get(&s.name).map(|c| (s.name.clone(), c.events.clone())))
            .collect()
    };
    let code = code.trim().trim_start_matches('#').to_ascii_lowercase();
    let (calendar, event) = resolve_ref(&code, &calendars)?;
    EventLink::to(calendar, event).ok_or_else(|| format!("#{code} 沒有 Google 的 id"))
}

/// The calendar check's settings (who judges, with which model, where it
/// posts) — the linked-reminder pass uses the same.
pub fn check_spec() -> Option<crate::config::schema::CalendarCheckSpec> {
    RUNTIME.get()?.check.clone()
}

/// [`link_state`] against kage's live copy.
pub fn link_state_now(link: &EventLink) -> LinkState {
    let Some(rt) = RUNTIME.get() else { return LinkState::Unknown };
    let caches = rt.caches.read().unwrap_or_else(|p| p.into_inner());
    match caches.get(&link.calendar) {
        Some(c) => link_state(link, c, &crate::cron::taipei_offset()),
        None => LinkState::Unknown,
    }
}

/// Re-examines reminders tied to events — set by the daemon (see
/// `CronScheduler::reconcile_linked`). Returns whether a change is waiting to
/// settle, so the loop polls every minute until it does.
pub type LinkRunner = std::sync::Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> + Send + Sync,
>;

static LINK_RUNNER: OnceLock<LinkRunner> = OnceLock::new();

/// Register the linked-reminder pass (once, at startup).
pub fn set_link_runner(runner: LinkRunner) {
    if LINK_RUNNER.set(runner).is_err() {
        warn!(target: "kage::calendar", "link runner already set — ignoring a second one");
    }
}

/// Add or delete.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProposalKind {
    /// Put `event` on the calendar.
    #[default]
    Add,
    /// Take `event` (with its Google id) off the calendar.
    Delete,
    /// Change the event to `event`; [`Proposal::before`] holds it as it was.
    Edit,
}

/// Where a proposal stands.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProposalStatus {
    /// Waiting for a family member.
    Pending,
    /// Someone pressed ✅ and the write is in flight — a second press waits.
    Adding,
    /// Google accepted it.
    Added {
        /// Google's id for the new event.
        event_id: String,
        /// Who confirmed.
        by: String,
    },
    /// Someone pressed ❌.
    Declined {
        /// Who declined.
        by: String,
    },
    /// Someone pressed ✅ on a deletion and it is in flight.
    Deleting,
    /// Google removed it.
    Deleted {
        /// Who confirmed.
        by: String,
    },
    /// Someone pressed ✅ on an edit and it is in flight.
    Editing,
    /// Google changed it.
    Edited {
        /// Who confirmed.
        by: String,
    },
    /// ✅ was pressed on a deletion or edit, but the event in Google no
    /// longer matched what the proposal showed — nothing was written.
    Stale,
}

/// What a family member sees when the event changed after it was proposed.
pub const STALE_NOTICE: &str = "這筆在提議後被改過，請重新提議";

/// An addition an agent proposed, waiting for (or past) a family member's
/// answer. Kept on disk so a restart does not orphan the buttons.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Proposal {
    /// Short id carried in the button data.
    pub id: String,
    /// Add (the default, so proposals saved before deletions existed still
    /// read) or delete.
    #[serde(default)]
    pub kind: ProposalKind,
    /// Calendar name.
    pub calendar: String,
    /// What to add, the event to delete as kage's copy had it, or the event
    /// as it will be after an edit.
    pub event: Event,
    /// Edits only: the event as it was when proposed (absent in files saved
    /// before edits existed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Event>,
    /// Which agent proposed it.
    pub proposed_by: String,
    /// When.
    pub created_at: DateTime<Utc>,
    /// Where it stands.
    pub status: ProposalStatus,
}

/// The message the buttons sit under.
pub fn proposal_text(p: &Proposal, tz: &FixedOffset) -> String {
    match p.kind {
        ProposalKind::Add => format!(
            "📅 要加到「{}」日曆嗎？\n{}\n（{} 提議；按 ✅ 才會寫進 Google 日曆）",
            p.calendar,
            event_line(&p.event, tz),
            p.proposed_by
        ),
        ProposalKind::Delete => format!(
            "🗑 要從「{}」日曆刪掉這筆嗎？\n{}\n（{} 提議；按 ✅ 才會從 Google 日曆刪除）",
            p.calendar,
            event_line(&p.event, tz),
            p.proposed_by
        ),
        ProposalKind::Edit => format!(
            "✏️ 要修改「{}」日曆的這筆嗎？\n原本：{}\n改成：{}\n（{} 提議；按 ✅ 才會改 Google 日曆）",
            p.calendar,
            p.before.as_ref().map(|b| event_line(b, tz)).unwrap_or_default(),
            event_line(&p.event, tz),
            p.proposed_by
        ),
    }
}

/// The confirmation message once ✅ found the event changed (or gone) in
/// Google after it was proposed. Pure.
pub fn stale_text(p: &Proposal, now_is: &Freshness, tz: &FixedOffset) -> String {
    let original = match p.kind {
        ProposalKind::Edit => p.before.as_ref().unwrap_or(&p.event),
        ProposalKind::Delete | ProposalKind::Add => &p.event,
    };
    let current = match now_is {
        Freshness::Changed(e) => format!("現在：{}", event_line(e, tz)),
        Freshness::Gone => "現在：這筆已經不在日曆上了".to_string(),
        Freshness::Same => "現在：沒有變".to_string(),
    };
    format!(
        "⚠ {STALE_NOTICE}（沒有動 Google 日曆）\n原本：{}\n{current}",
        event_line(original, tz)
    )
}

/// The ✅ / ❌ buttons' data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalendarCallback {
    /// ✅ add proposal `id`.
    Add(String),
    /// ❌ drop proposal `id`.
    Decline(String),
}

impl CalendarCallback {
    /// Wire form, well under Telegram's 64 bytes.
    pub fn to_data(&self) -> String {
        match self {
            Self::Add(id) => format!("cal+:{id}"),
            Self::Decline(id) => format!("cal-:{id}"),
        }
    }

    /// Parse a button's data; anything else is `None`.
    pub fn from_data(data: &str) -> Option<Self> {
        if let Some(id) = data.strip_prefix("cal+:").filter(|s| !s.is_empty()) {
            return Some(Self::Add(id.to_string()));
        }
        data.strip_prefix("cal-:")
            .filter(|s| !s.is_empty())
            .map(|id| Self::Decline(id.to_string()))
    }
}

/// Google's request body for an insert. Pure, so the shape is testable.
pub fn insert_body(e: &Event, description: &str) -> serde_json::Value {
    let mut body = serde_json::json!({ "summary": e.summary, "description": description });
    if let Some(l) = &e.location {
        body["location"] = serde_json::Value::String(l.clone());
    }
    if e.all_day {
        body["start"] = serde_json::json!({ "date": e.start });
        body["end"] = serde_json::json!({ "date": e.end });
    } else {
        body["start"] = serde_json::json!({ "dateTime": e.start, "timeZone": "Asia/Taipei" });
        body["end"] = serde_json::json!({ "dateTime": e.end, "timeZone": "Asia/Taipei" });
    }
    body
}

/// Move a proposal from Pending to `next`; anything else is refused with the
/// reason to show. Pure.
pub fn advance(p: &mut Proposal, next: ProposalStatus) -> Result<(), &'static str> {
    match (&p.status, &next) {
        (
            ProposalStatus::Pending,
            ProposalStatus::Adding
            | ProposalStatus::Deleting
            | ProposalStatus::Editing
            | ProposalStatus::Declined { .. },
        ) => {}
        (ProposalStatus::Adding, ProposalStatus::Added { .. } | ProposalStatus::Pending) => {}
        (
            ProposalStatus::Deleting,
            ProposalStatus::Deleted { .. } | ProposalStatus::Pending | ProposalStatus::Stale,
        ) => {}
        (
            ProposalStatus::Editing,
            ProposalStatus::Edited { .. } | ProposalStatus::Pending | ProposalStatus::Stale,
        ) => {}
        (ProposalStatus::Adding | ProposalStatus::Deleting | ProposalStatus::Editing, _) => {
            return Err("正在寫入中，稍等一下")
        }
        (ProposalStatus::Added { .. }, _) => return Err("這筆已經加進日曆了"),
        (ProposalStatus::Deleted { .. }, _) => return Err("這筆已經刪掉了"),
        (ProposalStatus::Edited { .. }, _) => return Err("這筆已經改好了"),
        (ProposalStatus::Declined { .. }, _) => return Err("這筆已經取消了"),
        (ProposalStatus::Stale, _) => return Err(STALE_NOTICE),
        (ProposalStatus::Pending, _) => return Err("這筆還沒確認"),
    }
    p.status = next;
    Ok(())
}

/// What a button press leads to: the new text of the confirmation message,
/// and whether the buttons should go (`done`) or stay for a retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PressOutcome {
    /// New message text.
    pub text: String,
    /// Remove the buttons.
    pub done: bool,
}

/// `<data_dir>/calendar/proposals.json`.
pub fn proposals_path(data_dir: &Path) -> PathBuf {
    data_dir.join("calendar").join("proposals.json")
}

fn save_proposals(rt: &Runtime, list: &[Proposal]) {
    let path = proposals_path(&rt.data_dir);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    match serde_json::to_string_pretty(list) {
        Ok(body) => {
            if std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, &path)).is_err() {
                warn!(target: "kage::calendar", "proposals not written");
            }
        }
        Err(e) => warn!(target: "kage::calendar", "proposals not serialised: {e}"),
    }
}

/// Register what an agent proposed: resolve each to a calendar it may use
/// (an ordinary one it can see), keep them, and return them for the buttons
/// plus reasons for any refused.
pub fn register_proposals(agent: &str, adds: Vec<AddRequest>, now: DateTime<Utc>) -> (Vec<Proposal>, Vec<String>) {
    let Some(rt) = RUNTIME.get() else {
        return (Vec::new(), if adds.is_empty() { Vec::new() } else { vec!["這個 kage 沒有設定日曆".to_string()] });
    };
    let usable: Vec<&CalendarSpec> = rt
        .specs
        .iter()
        .filter(|s| !s.holidays && visible_to(s, agent))
        .collect();
    let tz = crate::cron::taipei_offset();
    let existing: Vec<Event> = {
        let caches = rt.caches.read().unwrap_or_else(|p| p.into_inner());
        usable
            .iter()
            .filter_map(|s| caches.get(&s.name))
            .flat_map(|c| c.events.iter().cloned())
            .collect()
    };
    let mut made = Vec::new();
    let mut rejects = Vec::new();
    let mut list = rt.proposals.lock().unwrap_or_else(|p| p.into_inner());
    list.retain(|p| now - p.created_at < PROPOSAL_KEEP);
    for (i, add) in adds.into_iter().enumerate() {
        let target = match &add.cal {
            Some(name) => usable.iter().find(|s| &s.name == name).copied(),
            None => usable.first().copied(),
        };
        let Some(spec) = target else {
            rejects.push(format!(
                "沒有可以加入的日曆「{}」（可以用：{}）",
                add.cal.as_deref().unwrap_or(""),
                usable.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join("、")
            ));
            continue;
        };
        if let Some(dup) = duplicate_of(&add.event, &existing, &tz) {
            rejects.push(format!("「{}」日曆上已經有了：{}", add.event.summary, event_line_ref(dup, &tz)));
            continue;
        }
        let p = Proposal {
            id: format!("{}{i}", now.timestamp_millis()),
            kind: ProposalKind::Add,
            calendar: spec.name.clone(),
            event: add.event,
            before: None,
            proposed_by: agent.to_string(),
            created_at: now,
            status: ProposalStatus::Pending,
        };
        list.push(p.clone());
        made.push(p);
    }
    let snapshot = list.clone();
    drop(list);
    if !made.is_empty() {
        save_proposals(rt, &snapshot);
    }
    (made, rejects)
}

pub fn register_deletions(agent: &str, dels: Vec<DelRequest>, now: DateTime<Utc>) -> (Vec<Proposal>, Vec<String>) {
    let Some(rt) = RUNTIME.get() else {
        return (Vec::new(), if dels.is_empty() { Vec::new() } else { vec!["這個 kage 沒有設定日曆".to_string()] });
    };
    let calendars: Vec<(String, Vec<Event>)> = {
        let caches = rt.caches.read().unwrap_or_else(|p| p.into_inner());
        rt.specs
            .iter()
            .filter(|s| !s.holidays && visible_to(s, agent))
            .filter_map(|s| caches.get(&s.name).map(|c| (s.name.clone(), c.events.clone())))
            .collect()
    };
    let mut made = Vec::new();
    let mut rejects = Vec::new();
    for (i, del) in dels.into_iter().enumerate() {
        match resolve_ref(&del.code, &calendars) {
            Ok((calendar, event)) => made.push(Proposal {
                id: format!("{}d{i}", now.timestamp_millis()),
                kind: ProposalKind::Delete,
                calendar: calendar.to_string(),
                event: event.clone(),
                before: None,
                proposed_by: agent.to_string(),
                created_at: now,
                status: ProposalStatus::Pending,
            }),
            Err(e) => rejects.push(e),
        }
    }
    if !made.is_empty() {
        let mut list = rt.proposals.lock().unwrap_or_else(|p| p.into_inner());
        list.retain(|p| now - p.created_at < PROPOSAL_KEEP);
        list.extend(made.iter().cloned());
        let snapshot = list.clone();
        drop(list);
        save_proposals(rt, &snapshot);
    }
    (made, rejects)
}

/// Register what an agent asked to change: resolve each code against kage's
/// copy (never by title), apply the change to the event as the copy has it,
/// and keep before and after so the button shows both.
pub fn register_edits(agent: &str, edits: Vec<EditRequest>, now: DateTime<Utc>) -> (Vec<Proposal>, Vec<String>) {
    let Some(rt) = RUNTIME.get() else {
        return (Vec::new(), if edits.is_empty() { Vec::new() } else { vec!["這個 kage 沒有設定日曆".to_string()] });
    };
    let tz = crate::cron::taipei_offset();
    let calendars: Vec<(String, Vec<Event>)> = {
        let caches = rt.caches.read().unwrap_or_else(|p| p.into_inner());
        rt.specs
            .iter()
            .filter(|s| !s.holidays && visible_to(s, agent))
            .filter_map(|s| caches.get(&s.name).map(|c| (s.name.clone(), c.events.clone())))
            .collect()
    };
    let mut made = Vec::new();
    let mut rejects = Vec::new();
    for (i, edit) in edits.into_iter().enumerate() {
        let resolved = resolve_ref(&edit.code, &calendars)
            .and_then(|(calendar, before)| apply_edit(before, &edit, &tz).map(|after| (calendar, before, after)));
        match resolved {
            Ok((calendar, before, after)) => made.push(Proposal {
                id: format!("{}e{i}", now.timestamp_millis()),
                kind: ProposalKind::Edit,
                calendar: calendar.to_string(),
                event: after,
                before: Some(before.clone()),
                proposed_by: agent.to_string(),
                created_at: now,
                status: ProposalStatus::Pending,
            }),
            Err(e) => rejects.push(format!("#{}：{e}", edit.code)),
        }
    }
    if !made.is_empty() {
        let mut list = rt.proposals.lock().unwrap_or_else(|p| p.into_inner());
        list.retain(|p| now - p.created_at < PROPOSAL_KEEP);
        list.extend(made.iter().cloned());
        let snapshot = list.clone();
        drop(list);
        save_proposals(rt, &snapshot);
    }
    (made, rejects)
}

/// Read one event from Google as it is right now. `Ok(None)` when it is
/// gone (404/410 or cancelled).
async fn fetch_event(token: &str, calendar_id: &str, event_id: &str) -> Result<Option<Event>, String> {
    let resp = http()
        .get(event_url(calendar_id, event_id))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| format!("get request: {e}"))?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
        return Ok(None);
    }
    let text = resp.text().await.map_err(|e| format!("get body: {e}"))?;
    if !status.is_success() {
        return Err(format!("get {status}: {}", text.chars().take(200).collect::<String>()));
    }
    parse_single_event(&text)
}

/// What the write step of a confirmation came to.
enum WriteStep {
    /// Google accepted the write.
    Done,
    /// The event no longer matched the proposal; nothing was written.
    Stale(Freshness),
}

/// Patch one event; Google's new copy is not trusted locally — the caller
/// re-reads.
async fn patch_event(token: &str, calendar_id: &str, event_id: &str, body: &serde_json::Value) -> Result<(), String> {
    let resp = http()
        .patch(event_url(calendar_id, event_id))
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .map_err(|e| format!("patch request: {e}"))?;
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let text = resp.text().await.unwrap_or_default();
    Err(format!("patch {status}: {}", text.chars().take(200).collect::<String>()))
}

/// Google's URL for one event. Pure, so the shape is testable.
pub fn event_url(calendar_id: &str, event_id: &str) -> String {
    format!(
        "https://www.googleapis.com/calendar/v3/calendars/{}/events/{}",
        urlencode(calendar_id),
        urlencode(event_id)
    )
}

/// Delete one event. Google's 410 means it is already gone — what the family
/// asked for, so it counts as done.
async fn delete_event(token: &str, calendar_id: &str, event_id: &str) -> Result<(), String> {
    let resp = http()
        .delete(event_url(calendar_id, event_id))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| format!("delete request: {e}"))?;
    let status = resp.status();
    if status.is_success() || status == reqwest::StatusCode::GONE {
        return Ok(());
    }
    let text = resp.text().await.unwrap_or_default();
    Err(format!("delete {status}: {}", text.chars().take(200).collect::<String>()))
}

async fn insert_event(token: &str, calendar_id: &str, body: &serde_json::Value) -> Result<String, String> {
    let url = format!(
        "https://www.googleapis.com/calendar/v3/calendars/{}/events",
        urlencode(calendar_id)
    );
    let resp = http()
        .post(&url)
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .map_err(|e| format!("insert request: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| format!("insert body: {e}"))?;
    if !status.is_success() {
        return Err(format!("insert {status}: {}", text.chars().take(200).collect::<String>()));
    }
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("insert json: {e}"))?;
    v.get("id")
        .and_then(|i| i.as_str())
        .map(String::from)
        .ok_or_else(|| "insert response has no id".to_string())
}

/// Re-read one calendar from Google now, regardless of the one-minute rule —
/// after kage's own write succeeded, so every agent's next turn sees it.
async fn refresh_calendar_now(name: &str) {
    let Some(rt) = RUNTIME.get() else { return };
    let Some(spec) = rt.specs.iter().find(|s| s.name == name).cloned() else { return };
    let _one_at_a_time = rt.refresh.lock().await;
    let now = Utc::now();
    let _ = tokio::time::timeout(QUERY_TIMEOUT, refresh(rt, std::slice::from_ref(&spec), now)).await;
}

fn update_proposal(rt: &Runtime, id: &str, next: ProposalStatus) -> Result<Proposal, String> {
    let mut list = rt.proposals.lock().unwrap_or_else(|p| p.into_inner());
    let Some(p) = list.iter_mut().find(|p| p.id == id) else {
        return Err("找不到這個提議（可能已經過期）".to_string());
    };
    advance(p, next).map_err(String::from)?;
    let out = p.clone();
    let snapshot = list.clone();
    drop(list);
    save_proposals(rt, &snapshot);
    Ok(out)
}

/// ✅ pressed by `by`: write to Google; on Google's success re-read the
/// calendar (never patch the copy locally) and say so; on failure keep the
/// buttons for another try.
pub async fn confirm(id: &str, by: &str) -> PressOutcome {
    let Some(rt) = RUNTIME.get() else {
        return PressOutcome { text: "⚠ 這個 kage 沒有設定日曆".into(), done: true };
    };
    let kind = rt
        .proposals
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .find(|p| p.id == id)
        .map(|p| p.kind);
    match kind {
        Some(ProposalKind::Delete) => confirm_delete(rt, id, by).await,
        Some(ProposalKind::Edit) => confirm_edit(rt, id, by).await,
        // An unknown id falls through to the add path, which reports it.
        Some(ProposalKind::Add) | None => confirm_add(rt, id, by).await,
    }
}

/// ✅ on a deletion: Google deletes, then — only then — kage re-reads.
async fn confirm_delete(rt: &Runtime, id: &str, by: &str) -> PressOutcome {
    let tz = crate::cron::taipei_offset();
    let p = match update_proposal(rt, id, ProposalStatus::Deleting) {
        Ok(p) => p,
        Err(e) => return PressOutcome { text: format!("⚠ {e}"), done: !e.contains("稍等") },
    };
    let Some(spec) = rt.specs.iter().find(|s| s.name == p.calendar).cloned() else {
        let _ = update_proposal(rt, id, ProposalStatus::Pending);
        return PressOutcome { text: format!("⚠ 日曆「{}」已不在設定裡", p.calendar), done: true };
    };
    let Some(event_id) = p.event.id.clone() else {
        let _ = update_proposal(rt, id, ProposalStatus::Pending);
        return PressOutcome { text: "⚠ 這筆沒有 Google 的 id，請在 Google 日曆刪".into(), done: true };
    };
    let removed = tokio::time::timeout(QUERY_TIMEOUT, async {
        let token = access_token(rt).await?;
        // Read Google's copy first: someone may have changed it since the
        // proposal. Already gone is what the family asked for.
        let current = fetch_event(&token, &spec.id, &event_id).await.map_err(|e| format!("讀不到現況：{e}"))?;
        match freshness(&p.event, current.as_ref()) {
            Freshness::Changed(now_is) => return Ok(WriteStep::Stale(Freshness::Changed(now_is))),
            Freshness::Same | Freshness::Gone => {}
        }
        delete_event(&token, &spec.id, &event_id).await.map(|()| WriteStep::Done)
    })
    .await
    .unwrap_or_else(|_| Err(format!("逾時（超過 {} 秒）", QUERY_TIMEOUT.as_secs())));
    match removed {
        Ok(WriteStep::Stale(now_is)) => {
            let _ = update_proposal(rt, id, ProposalStatus::Stale);
            refresh_calendar_now(&spec.name).await;
            info!(target: "kage::calendar", calendar = spec.name, proposal = id, "delete refused: event changed since proposed");
            PressOutcome { text: stale_text(&p, &now_is, &tz), done: true }
        }
        Ok(WriteStep::Done) => {
            let _ = update_proposal(rt, id, ProposalStatus::Deleted { by: by.to_string() });
            // Google's success is the only trigger for kage's copy.
            refresh_calendar_now(&spec.name).await;
            info!(target: "kage::calendar", calendar = spec.name, proposal = id, "event deleted via confirmation");
            PressOutcome {
                text: format!("🗑 已從「{}」刪除：{}（{by} 確認）", spec.name, event_line(&p.event, &tz)),
                done: true,
            }
        }
        Err(e) => {
            let _ = update_proposal(rt, id, ProposalStatus::Pending);
            warn!(target: "kage::calendar", proposal = id, "delete failed: {e}");
            PressOutcome {
                text: format!("{}\n⚠ 沒刪成功：{e}（可以再按一次）", proposal_text(&p, &tz)),
                done: false,
            }
        }
    }
}

/// ✅ on an edit: Google patches the same event (same id, so reminders tied
/// to it follow), then — only then — kage re-reads.
async fn confirm_edit(rt: &Runtime, id: &str, by: &str) -> PressOutcome {
    let tz = crate::cron::taipei_offset();
    let p = match update_proposal(rt, id, ProposalStatus::Editing) {
        Ok(p) => p,
        Err(e) => return PressOutcome { text: format!("⚠ {e}"), done: !e.contains("稍等") },
    };
    let Some(spec) = rt.specs.iter().find(|s| s.name == p.calendar).cloned() else {
        let _ = update_proposal(rt, id, ProposalStatus::Pending);
        return PressOutcome { text: format!("⚠ 日曆「{}」已不在設定裡", p.calendar), done: true };
    };
    let (Some(before), Some(event_id)) = (p.before.clone(), p.event.id.clone()) else {
        let _ = update_proposal(rt, id, ProposalStatus::Pending);
        return PressOutcome { text: "⚠ 這筆沒有 Google 的 id，請在 Google 日曆改".into(), done: true };
    };
    let body = patch_body(&before, &p.event);
    let changed = tokio::time::timeout(QUERY_TIMEOUT, async {
        let token = access_token(rt).await?;
        // Read Google's copy first and compare with 「原本」: a change made
        // after the proposal must not be overwritten, and a deleted event
        // must not be patched.
        let current = fetch_event(&token, &spec.id, &event_id).await.map_err(|e| format!("讀不到現況：{e}"))?;
        match freshness(&before, current.as_ref()) {
            Freshness::Same => {}
            stale @ (Freshness::Changed(_) | Freshness::Gone) => return Ok(WriteStep::Stale(stale)),
        }
        patch_event(&token, &spec.id, &event_id, &body).await.map(|()| WriteStep::Done)
    })
    .await
    .unwrap_or_else(|_| Err(format!("逾時（超過 {} 秒）", QUERY_TIMEOUT.as_secs())));
    match changed {
        Ok(WriteStep::Stale(now_is)) => {
            let _ = update_proposal(rt, id, ProposalStatus::Stale);
            refresh_calendar_now(&spec.name).await;
            info!(target: "kage::calendar", calendar = spec.name, proposal = id, "edit refused: event changed since proposed");
            PressOutcome { text: stale_text(&p, &now_is, &tz), done: true }
        }
        Ok(WriteStep::Done) => {
            let _ = update_proposal(rt, id, ProposalStatus::Edited { by: by.to_string() });
            // Google's success is the only trigger for kage's copy.
            refresh_calendar_now(&spec.name).await;
            info!(target: "kage::calendar", calendar = spec.name, proposal = id, "event edited via confirmation");
            PressOutcome {
                text: format!("✏️ 已修改「{}」：{}（{by} 確認）", spec.name, event_line(&p.event, &tz)),
                done: true,
            }
        }
        Err(e) => {
            let _ = update_proposal(rt, id, ProposalStatus::Pending);
            warn!(target: "kage::calendar", proposal = id, "edit failed: {e}");
            PressOutcome {
                text: format!("{}\n⚠ 沒改成功：{e}（可以再按一次）", proposal_text(&p, &tz)),
                done: false,
            }
        }
    }
}

/// ✅ on an addition.
async fn confirm_add(rt: &Runtime, id: &str, by: &str) -> PressOutcome {
    let tz = crate::cron::taipei_offset();
    let p = match update_proposal(rt, id, ProposalStatus::Adding) {
        Ok(p) => p,
        Err(e) => return PressOutcome { text: format!("⚠ {e}"), done: !e.contains("稍等") },
    };
    let Some(spec) = rt.specs.iter().find(|s| s.name == p.calendar).cloned() else {
        let _ = update_proposal(rt, id, ProposalStatus::Pending);
        return PressOutcome { text: format!("⚠ 日曆「{}」已不在設定裡", p.calendar), done: true };
    };
    let description = format!("由 kage 新增（{} 提議，{by} 確認）", p.proposed_by);
    let body = insert_body(&p.event, &description);
    let written = tokio::time::timeout(QUERY_TIMEOUT, async {
        let token = access_token(rt).await?;
        insert_event(&token, &spec.id, &body).await
    })
    .await
    .unwrap_or_else(|_| Err(format!("逾時（超過 {} 秒）", QUERY_TIMEOUT.as_secs())));
    match written {
        Ok(event_id) => {
            let _ = update_proposal(rt, id, ProposalStatus::Added { event_id, by: by.to_string() });
            // Google's success is the only trigger for kage's copy.
            refresh_calendar_now(&spec.name).await;
            info!(target: "kage::calendar", calendar = spec.name, proposal = id, "event added via confirmation");
            let mut text = format!("✅ 已加入「{}」：{}（{by} 確認）", spec.name, event_line(&p.event, &tz));
            if let (Some(r), false) = (&rt.reminders, p.event.all_day) {
                text.push_str(&format!("\n⏰ 開始前 {} 分鐘會提醒", r.before_minutes));
            }
            PressOutcome { text, done: true }
        }
        Err(e) => {
            let _ = update_proposal(rt, id, ProposalStatus::Pending);
            warn!(target: "kage::calendar", proposal = id, "insert failed: {e}");
            PressOutcome {
                text: format!("{}\n⚠ 沒加成功：{e}（可以再按一次）", proposal_text(&p, &tz)),
                done: false,
            }
        }
    }
}

/// ❌ pressed by `by`.
pub fn decline(id: &str, by: &str) -> PressOutcome {
    let tz = crate::cron::taipei_offset();
    let Some(rt) = RUNTIME.get() else {
        return PressOutcome { text: "⚠ 這個 kage 沒有設定日曆".into(), done: true };
    };
    match update_proposal(rt, id, ProposalStatus::Declined { by: by.to_string() }) {
        Ok(p) => PressOutcome {
            text: match p.kind {
                ProposalKind::Add => format!("❌ 沒有加入：{}（{by}）", event_line(&p.event, &tz)),
                ProposalKind::Delete => format!("❌ 沒有刪除：{}（{by}）", event_line(&p.event, &tz)),
                ProposalKind::Edit => format!(
                    "❌ 沒有修改：{}（{by}）",
                    event_line(p.before.as_ref().unwrap_or(&p.event), &tz)
                ),
            },
            done: true,
        },
        Err(e) => PressOutcome { text: format!("⚠ {e}"), done: !e.contains("稍等") },
    }
}

// ───────────────────────────── runtime ─────────────────────────────

struct Runtime {
    data_dir: PathBuf,
    specs: Vec<CalendarSpec>,
    caches: RwLock<HashMap<String, CalendarCache>>,
    seen: Mutex<HashMap<String, (u64, DateTime<Utc>)>>,
    token: tokio::sync::Mutex<Option<(String, DateTime<Utc>)>>,
    refresh: tokio::sync::Mutex<()>,
    check: Option<crate::config::schema::CalendarCheckSpec>,
    /// The service account's e-mail, learnt when the key is loaded — events
    /// it created are kage's own and skip the check.
    kage_email: Mutex<Option<String>>,
    pending: Mutex<Pending>,
    /// Wakes the background loop early when a change starts waiting.
    wake: tokio::sync::Notify,
    reminders: Option<crate::config::schema::CalendarRemindersSpec>,
    remind: Mutex<RemindState>,
    proposals: Mutex<Vec<Proposal>>,
}

fn has_pending(rt: &Runtime) -> bool {
    !rt.pending.lock().unwrap_or_else(|p| p.into_inner()).items.is_empty()
}

/// Hand over the pending changes once they have settled, with kage's findings
/// computed against the current copies. `None` while there is nothing, it has
/// not settled, or no check is configured.
pub fn take_settled(now: DateTime<Utc>) -> Option<ChangeBatch> {
    let rt = RUNTIME.get()?;
    let check = rt.check.clone()?;
    let items = {
        let mut pending = rt.pending.lock().unwrap_or_else(|p| p.into_inner());
        let ready = !pending.items.is_empty()
            && pending.last_change_at.is_some_and(|t| settled(t, now));
        if !ready {
            return None;
        }
        pending.last_change_at = None;
        std::mem::take(&mut pending.items)
    };
    let tz = crate::cron::taipei_offset();
    let (cals, hols) = copies_for(rt, &check.agent);
    let others: Vec<&Event> = cals.iter().flat_map(|c| c.events.iter()).collect();
    let days_off: Vec<&Event> = hols
        .iter()
        .flat_map(|c| c.events.iter())
        .filter(|e| e.day_off)
        .collect();
    let items = items
        .into_iter()
        .map(|(calendar, event)| {
            let findings = rule_findings(&event, &others, &days_off, now, &tz);
            ChangedItem {
                calendar,
                event,
                findings,
            }
        })
        .collect();
    Some(ChangeBatch { check, items })
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

fn http() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::http::client_builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| crate::http::client())
    })
}

/// Set up from config: load the local copies, then keep them warm in the
/// background, run the change check and post reminders when configured.
/// Nothing configured → nothing set up, every other function is inert, no key
/// file is needed.
pub fn init(
    data_dir: &Path,
    specs: Vec<CalendarSpec>,
    check: Option<crate::config::schema::CalendarCheckSpec>,
    reminders: Option<crate::config::schema::CalendarRemindersSpec>,
) {
    if specs.is_empty() {
        info!(target: "kage::calendar", "no calendars configured");
        return;
    }
    let mut caches = HashMap::new();
    for spec in &specs {
        let copy = read_cache(&cache_path(data_dir, &spec.name))
            .filter(|c| c.id == spec.id)
            .unwrap_or_else(|| CalendarCache::empty(spec));
        caches.insert(spec.name.clone(), copy);
    }
    let names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
    let runtime = Runtime {
        data_dir: data_dir.to_path_buf(),
        specs,
        caches: RwLock::new(caches),
        seen: Mutex::new(HashMap::new()),
        token: tokio::sync::Mutex::new(None),
        refresh: tokio::sync::Mutex::new(()),
        check,
        kage_email: Mutex::new(None),
        pending: Mutex::new(Pending::default()),
        wake: tokio::sync::Notify::new(),
        remind: Mutex::new(
            std::fs::read_to_string(remind_state_path(data_dir))
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default(),
        ),
        reminders,
        proposals: Mutex::new(
            std::fs::read_to_string(proposals_path(data_dir))
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default(),
        ),
    };
    if RUNTIME.set(runtime).is_err() {
        warn!(target: "kage::calendar", "calendar already initialised — ignoring a second init");
        return;
    }
    info!(target: "kage::calendar", calendars = ?names, "calendars loaded from local copies");
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        // Warm once now, then keep the local copy current even when nobody
        // talks. ensure_fresh's own one-minute rule and lock make this cheap
        // to combine with the per-turn refresh. While changes wait to settle
        // the loop polls every minute; a change found by a turn's refresh
        // wakes it early.
        handle.spawn(async {
            loop {
                ensure_fresh(Utc::now()).await;
                if let Some(batch) = take_settled(Utc::now()) {
                    match CHECK_RUNNER.get() {
                        Some(run) => run(batch).await,
                        None => warn!(target: "kage::calendar", "calendar changes settled but no check runner is set"),
                    }
                }
                // Reminders and the digest, from the copy just refreshed —
                // a moved or deleted event is already reflected.
                run_reminders(Utc::now()).await;
                // Reminders tied to events: a move or deletion found in the
                // copy just refreshed is weighed once it has settled.
                let links_waiting = match LINK_RUNNER.get() {
                    Some(run) => run().await,
                    None => false,
                };
                let Some(rt) = RUNTIME.get() else { return };
                let mut wait = if has_pending(rt) || links_waiting { CHECK_POLL } else { BACKGROUND_EVERY };
                // Wake exactly for the next reminder or digest.
                let now = Utc::now();
                if let Some(at) = next_wake(rt, now) {
                    let until = (at - now).to_std().unwrap_or(MIN_WAIT).max(MIN_WAIT);
                    wait = wait.min(until);
                }
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = rt.wake.notified() => {}
                }
            }
        });
    }
}

/// What changed between two copies of a calendar, for the log — `None` when
/// nothing did. A moved or edited event counts as one removed + one added.
/// Compared by content ([`same_content`]), so a copy written before ids were
/// kept does not read as "everything changed".
pub fn describe_change(old: &[Event], new: &[Event]) -> Option<String> {
    let added = new.iter().filter(|e| !old.iter().any(|o| same_content(o, e))).count();
    let removed = old.iter().filter(|e| !new.iter().any(|n| same_content(n, e))).count();
    if added == 0 && removed == 0 {
        return None;
    }
    Some(format!("{} → {} 筆（新增 {added}、移除 {removed}）", old.len(), new.len()))
}

fn due(rt: &Runtime, now: DateTime<Utc>) -> Vec<CalendarSpec> {
    let caches = rt.caches.read().unwrap_or_else(|p| p.into_inner());
    rt.specs
        .iter()
        .filter(|s| is_due(s, caches.get(&s.name), now))
        .cloned()
        .collect()
}

fn record(rt: &Runtime, spec: &CalendarSpec, now: DateTime<Utc>, result: Result<(Vec<Event>, DateTime<Utc>, DateTime<Utc>), String>) {
    let kage_email = rt.kage_email.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let mut changed: Vec<Event> = Vec::new();
    let snapshot = {
        let mut caches = rt.caches.write().unwrap_or_else(|p| p.into_inner());
        let c = caches
            .entry(spec.name.clone())
            .or_insert_with(|| CalendarCache::empty(spec));
        c.id = spec.id.clone();
        c.holidays = spec.holidays;
        c.attempted_at = Some(now);
        match result {
            Ok((events, from, to)) => {
                // First load is not a change; after that, say what moved and
                // queue what a family member added or changed for the check.
                if c.synced_at.is_some() {
                    crate::proactive::observe_calendar(spec, c, &events, from, to, now);
                    if let Some(change) = describe_change(&c.events, &events) {
                        info!(target: "kage::calendar", calendar = spec.name, "calendar changed: {change}");
                    }
                    if rt.check.is_some() && !spec.holidays {
                        changed = collect_changes(&c.events, &events, kage_email.as_deref());
                    }
                }
                c.events = events;
                c.synced_at = Some(now);
                c.window_from = Some(from);
                c.window_to = Some(to);
                c.last_error = None;
                c.last_error_at = None;
                note_attempt(c, true);
            }
            Err(e) => {
                note_attempt(c, false);
                warn!(target: "kage::calendar", calendar = spec.name, failures = c.failures, "refresh failed: {e}");
                c.last_error = Some(e);
                c.last_error_at = Some(now);
            }
        }
        c.clone()
    };
    if let Err(e) = write_cache(&cache_path(&rt.data_dir, &spec.name), &snapshot) {
        warn!(target: "kage::calendar", calendar = spec.name, "local copy not written: {e}");
    }
    // Queue after the copy lock is released (take_settled locks pending, then
    // the copies — never both the other way round).
    if !changed.is_empty() {
        {
            let mut pending = rt.pending.lock().unwrap_or_else(|p| p.into_inner());
            for e in changed {
                pending.items.retain(|(_, p)| !same_content(p, &e));
                pending.items.push((spec.name.clone(), e));
            }
            pending.last_change_at = Some(now);
        }
        info!(target: "kage::calendar", calendar = spec.name, "change queued for the check after it settles");
        rt.wake.notify_one();
    }
}

async fn fetch_token(key: &ServiceAccountKey, now: DateTime<Utc>) -> Result<(String, i64), String> {
    let assertion = build_assertion(key, now)?;
    let body = format!("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={assertion}");
    let resp = http()
        .post(&key.token_uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|e| format!("token request: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| format!("token body: {e}"))?;
    if !status.is_success() {
        return Err(format!("token {status}: {}", text.chars().take(200).collect::<String>()));
    }
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("token json: {e}"))?;
    let token = v
        .get("access_token")
        .and_then(|t| t.as_str())
        .map(String::from)
        .ok_or_else(|| "token response has no access_token".to_string())?;
    let ttl = v.get("expires_in").and_then(|t| t.as_i64()).unwrap_or(3600);
    Ok((token, ttl))
}

async fn access_token(rt: &Runtime) -> Result<String, String> {
    let mut slot = rt.token.lock().await;
    let now = Utc::now();
    if let Some((t, exp)) = slot.as_ref() {
        if *exp > now + chrono::Duration::seconds(60) {
            return Ok(t.clone());
        }
    }
    let key = load_key(&key_path(&rt.data_dir))?;
    *rt.kage_email.lock().unwrap_or_else(|p| p.into_inner()) = Some(key.client_email.clone());
    let (token, ttl) = fetch_token(&key, now).await?;
    *slot = Some((token.clone(), now + chrono::Duration::seconds(ttl)));
    Ok(token)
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

async fn fetch_events(
    token: &str,
    calendar_id: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    holidays: bool,
) -> Result<Vec<Event>, String> {
    let base = format!(
        "https://www.googleapis.com/calendar/v3/calendars/{}/events",
        urlencode(calendar_id)
    );
    let mut all = Vec::new();
    let mut page: Option<String> = None;
    for _ in 0..5 {
        let mut params = vec![
            ("singleEvents", "true".to_string()),
            ("orderBy", "startTime".to_string()),
            ("timeZone", "Asia/Taipei".to_string()),
            ("maxResults", "250".to_string()),
            ("timeMin", from.to_rfc3339()),
            ("timeMax", to.to_rfc3339()),
        ];
        if let Some(p) = &page {
            params.push(("pageToken", p.clone()));
        }
        let url = reqwest::Url::parse_with_params(&base, &params).map_err(|e| format!("events url: {e}"))?;
        let resp = http()
            .get(url)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| format!("events request: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| format!("events body: {e}"))?;
        if !status.is_success() {
            return Err(format!("events {status}: {}", text.chars().take(200).collect::<String>()));
        }
        let (events, next) = parse_events(&text, holidays)?;
        all.extend(events);
        match next {
            Some(n) => page = Some(n),
            None => break,
        }
    }
    all.sort_by(|a, b| a.start.cmp(&b.start));
    Ok(all)
}

fn mirror_window(spec: &CalendarSpec, now: DateTime<Utc>, tz: &FixedOffset) -> (DateTime<Utc>, DateTime<Utc>) {
    let ahead = if spec.holidays { HOLIDAY_MIRROR_FUTURE_DAYS } else { MIRROR_FUTURE_DAYS };
    (day_start(now, tz, -MIRROR_PAST_DAYS), day_start(now, tz, ahead))
}

async fn refresh(rt: &Runtime, due: &[CalendarSpec], now: DateTime<Utc>) {
    let tz = crate::cron::taipei_offset();
    let token = match access_token(rt).await {
        Ok(t) => t,
        Err(e) => {
            for spec in due {
                record(rt, spec, now, Err(e.clone()));
            }
            return;
        }
    };
    for spec in due {
        let (from, to) = mirror_window(spec, now, &tz);
        let result = fetch_events(&token, &spec.id, from, to, spec.holidays)
            .await
            .map(|events| (events, from, to));
        record(rt, spec, now, result);
    }
}

/// Bring every calendar's local copy up to date before a turn: fetch the ones
/// last attempted more than their freshness window ago, at most
/// [`REFRESH_TIMEOUT`]. Concurrent callers share one fetch. A timeout or
/// error leaves the copy as it was and records why, which the next block
/// shows. Inert when no calendar is configured.
pub async fn ensure_fresh(now: DateTime<Utc>) {
    let Some(rt) = RUNTIME.get() else { return };
    if due(rt, now).is_empty() {
        return;
    }
    let _one_at_a_time = rt.refresh.lock().await;
    // Another turn may have refreshed while this one waited.
    let now = Utc::now();
    let due_now = due(rt, now);
    if due_now.is_empty() {
        return;
    }
    if tokio::time::timeout(REFRESH_TIMEOUT, refresh(rt, &due_now, now)).await.is_err() {
        let attempted: Vec<CalendarSpec> = {
            let caches = rt.caches.read().unwrap_or_else(|p| p.into_inner());
            due_now
                .iter()
                .filter(|s| caches.get(&s.name).and_then(|c| c.attempted_at) != Some(now))
                .cloned()
                .collect()
        };
        for spec in &attempted {
            record(rt, spec, now, Err(format!("逾時（超過 {} 秒），沿用上次資料", REFRESH_TIMEOUT.as_secs())));
        }
    }
}

fn copies_for(rt: &Runtime, agent: &str) -> (Vec<CalendarCache>, Vec<CalendarCache>) {
    let caches = rt.caches.read().unwrap_or_else(|p| p.into_inner());
    let mut cals = Vec::new();
    let mut hols = Vec::new();
    for spec in rt.specs.iter().filter(|s| visible_to(s, agent)) {
        if let Some(c) = caches.get(&spec.name) {
            if spec.holidays {
                hols.push(c.clone());
            } else {
                cals.push(c.clone());
            }
        }
    }
    (cals, hols)
}

/// The block for an interactive turn of `agent`. Call [`ensure_fresh`] first
/// and [`mark_seen`] after the turn succeeded.
pub fn turn_block(agent: &str, now: DateTime<Utc>) -> TurnBlock {
    let Some(rt) = RUNTIME.get() else { return TurnBlock::default() };
    let (cals, hols) = copies_for(rt, agent);
    let last = rt
        .seen
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(agent)
        .copied();
    let cals: Vec<&CalendarCache> = cals.iter().collect();
    let hols: Vec<&CalendarCache> = hols.iter().collect();
    compose_turn_block(&cals, &hols, now, &crate::cron::taipei_offset(), last, false)
}

/// Record that `agent` was shown the full list in `block` (no-op when the
/// block only carried the one-line summary).
pub fn mark_seen(agent: &str, block: &TurnBlock, now: DateTime<Utc>) {
    let (Some(rt), Some(hash)) = (RUNTIME.get(), block.full_hash) else { return };
    rt.seen
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(agent.to_string(), (hash, now));
}

/// The block for a cron turn: always the full list — an ephemeral session
/// has no earlier turn to have seen it in.
pub fn cron_block(agent: &str, now: DateTime<Utc>) -> String {
    let Some(rt) = RUNTIME.get() else { return String::new() };
    let (cals, hols) = copies_for(rt, agent);
    let cals: Vec<&CalendarCache> = cals.iter().collect();
    let hols: Vec<&CalendarCache> = hols.iter().collect();
    compose_turn_block(&cals, &hols, now, &crate::cron::taipei_offset(), None, true).text
}

/// The shared-grounding rules for `agent`; empty when it sees no calendar.
pub fn capability_instructions(agent: &str) -> String {
    let Some(rt) = RUNTIME.get() else { return String::new() };
    let names: Vec<String> = rt
        .specs
        .iter()
        .filter(|s| visible_to(s, agent))
        .map(|s| s.name.clone())
        .collect();
    if names.is_empty() {
        return String::new();
    }
    capability_text(&names, rt.reminders.as_ref())
}

/// The calendar's line on the per-turn must-know card (see
/// `startup_context::must_know_card`); `None` when this agent sees no
/// calendar — the same condition under which the full rules are empty.
pub fn card_line(agent: &str) -> Option<String> {
    let rt = RUNTIME.get()?;
    if !rt.specs.iter().any(|s| visible_to(s, agent)) {
        return None;
    }
    Some(card_text())
}

/// The calendar card line itself. Pure, so the wording is testable.
pub fn card_text() -> String {
    "行事曆只經 kage：查 [KAGE_CAL: 起, 迄]；有日期的事一確定就提議 [KAGE_CAL_ADD: at=…, title=…]，改用 [KAGE_CAL_EDIT: ref=#代號, …]、刪用 [KAGE_CAL_DEL: ref=#代號]（家人按確認才算，別說已完成）；星期照標示。"
        .to_string()
}

/// Answer an agent's `[KAGE_CAL]` queries: from kage's copy when the range
/// lies inside it, otherwise one read from Google for that range (not kept).
/// Refusals and failures are spelled out, never silent.
pub async fn answer_queries(agent: &str, queries: &[CalQuery], rejects: &[String], now: DateTime<Utc>) -> String {
    let mut out: Vec<String> = rejects.iter().map(|r| format!("⚠ {r}")).collect();
    let Some(rt) = RUNTIME.get() else {
        out.push("⚠ 這個 kage 沒有設定任何日曆。".to_string());
        return out.join("\n");
    };
    ensure_fresh(now).await;
    let tz = crate::cron::taipei_offset();
    for q in queries {
        let specs: Vec<&CalendarSpec> = rt
            .specs
            .iter()
            .filter(|s| visible_to(s, agent))
            .filter(|s| q.cal.as_deref().is_none_or(|c| c == s.name))
            .collect();
        if specs.is_empty() {
            let names: Vec<&str> = rt
                .specs
                .iter()
                .filter(|s| visible_to(s, agent))
                .map(|s| s.name.as_str())
                .collect();
            out.push(format!(
                "⚠ 找不到日曆「{}」。你看得到的：{}",
                q.cal.as_deref().unwrap_or(""),
                names.join("、")
            ));
            continue;
        }
        let start = midnight(q.from, &tz);
        let end = midnight(q.to + chrono::Duration::days(1), &tz);
        for spec in specs {
            let copy = rt
                .caches
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .get(&spec.name)
                .cloned();
            let covered = copy.as_ref().is_some_and(|c| {
                c.synced_at.is_some()
                    && c.window_from.is_some_and(|w| w <= start)
                    && c.window_to.is_some_and(|w| w >= end)
            });
            let events = if covered {
                copy.map(|c| c.events).unwrap_or_default()
            } else {
                let fetched = tokio::time::timeout(QUERY_TIMEOUT, async {
                    let token = access_token(rt).await?;
                    fetch_events(&token, &spec.id, start, end, spec.holidays).await
                })
                .await;
                match fetched {
                    Ok(Ok(events)) => events,
                    Ok(Err(e)) => {
                        out.push(format!("⚠ {}：讀取失敗（{e}）", spec.name));
                        continue;
                    }
                    Err(_) => {
                        out.push(format!("⚠ {}：讀取逾時（超過 {} 秒）", spec.name, QUERY_TIMEOUT.as_secs()));
                        continue;
                    }
                }
            };
            out.push(render_calendar_range(&spec.name, spec.holidays, &events, q.from, q.to, &tz));
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    // One in-memory key per test process. No disk fixture or real credentials.
    fn key() -> ServiceAccountKey {
        static TEST_PEM: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let pem = TEST_PEM.get_or_init(|| {
            let rsa = openssl::rsa::Rsa::generate(2048).expect("test RSA key");
            let pair = openssl::pkey::PKey::from_rsa(rsa).expect("test key pair");
            String::from_utf8(pair.private_key_to_pem_pkcs8().expect("encode test key"))
                .expect("PEM is ASCII")
        });
        ServiceAccountKey {
            client_email: "kage-test@example.iam.gserviceaccount.com".into(),
            private_key: pem.clone(),
            token_uri: default_token_uri(),
        }
    }

    fn tz() -> FixedOffset {
        crate::cron::taipei_offset()
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn spec(name: &str, agents: &[&str], holidays: bool) -> CalendarSpec {
        CalendarSpec {
            name: name.into(),
            id: format!("{name}@group.calendar.google.com"),
            agents: agents.iter().map(|s| s.to_string()).collect(),
            holidays,
        }
    }

    fn timed(start: &str, end: &str, title: &str) -> Event {
        Event {
            start: start.into(),
            end: end.into(),
            all_day: false,
            summary: title.into(),
            location: None,
            day_off: false,
            id: None,
            creator: None,
        }
    }

    fn holiday(date: &str, next: &str, title: &str, day_off: bool) -> Event {
        Event {
            start: date.into(),
            end: next.into(),
            all_day: true,
            summary: title.into(),
            location: None,
            day_off,
            id: None,
            creator: None,
        }
    }

    fn copy(name: &str, holidays: bool, events: Vec<Event>, synced: &str) -> CalendarCache {
        CalendarCache {
            synced_at: Some(at(synced)),
            attempted_at: Some(at(synced)),
            events,
            ..CalendarCache::empty(&spec(name, &[], holidays))
        }
    }

    fn now() -> DateTime<Utc> {
        at("2026-10-23T08:00:00Z")
    }

    fn family() -> CalendarCache {
        copy(
            "家族",
            false,
            vec![
                timed("2026-10-23T19:00:00+08:00", "2026-10-23T20:00:00+08:00", "晚餐"),
                timed("2026-10-25T09:30:00+08:00", "2026-10-25T10:00:00+08:00", "讀書會"),
                timed("2026-10-27T10:00:00+08:00", "2026-10-27T11:00:00+08:00", "會議"),
                timed("2026-11-20T10:00:00+08:00", "2026-11-20T11:00:00+08:00", "很久以後"),
            ],
            "2026-10-23T07:59:00Z",
        )
    }

    fn taiwan() -> CalendarCache {
        copy(
            "台灣節日",
            true,
            vec![
                holiday("2026-10-25", "2026-10-26", "台灣光復節", false),
                holiday("2026-10-26", "2026-10-27", "台灣光復節 補假", true),
                holiday("2026-11-01", "2026-11-02", "某節慶", false),
                holiday("2026-12-25", "2026-12-26", "行憲紀念日", true),
            ],
            "2026-10-23T07:00:00Z",
        )
    }

    #[test]
    fn assertion_is_rs256_with_the_right_claims_and_really_verifies() {
        let n = at("2026-10-23T06:00:00Z");
        let jwt = build_assertion(&key(), n).unwrap();
        let (header, claims) = decode_jwt(&jwt).unwrap();
        assert_eq!(header["alg"], "RS256");
        assert_eq!(header["typ"], "JWT");
        assert_eq!(claims["iss"], "kage-test@example.iam.gserviceaccount.com");
        assert_eq!(claims["scope"], SCOPE);
        assert_eq!(claims["aud"], "https://oauth2.googleapis.com/token");
        assert_eq!(claims["iat"], n.timestamp());
        assert_eq!(claims["exp"], n.timestamp() + TOKEN_TTL_SECS);
        verify_with_key(&key(), &jwt).expect("signature must verify with the key's own public key");
        let (input, sig) = jwt.rsplit_once('.').unwrap();
        let tampered = format!("{}x.{sig}", &input[..input.len() - 1]);
        assert!(verify_with_key(&key(), &tampered).is_err());
    }

    #[test]
    fn pem_and_key_file_problems_are_reported_not_panicked() {
        assert!(pem_to_der("").is_err());
        assert!(pem_to_der("@@@").is_err());
        let mut bad = key();
        bad.private_key = "AAAA".into();
        assert!(build_assertion(&bad, at("2026-10-23T06:00:00Z")).is_err());
        let dir = tempfile::tempdir().unwrap();
        assert!(load_key(&dir.path().join("missing.json")).is_err());
        std::fs::write(dir.path().join("k.json"), r#"{"client_email":"","private_key":""}"#).unwrap();
        assert!(load_key(&dir.path().join("k.json")).is_err());
    }

    #[test]
    fn key_path_prefers_the_env_override() {
        let dd = Path::new("/data");
        assert_eq!(key_path_from(dd, None), PathBuf::from("/data/gcal-sa.json"));
        assert_eq!(key_path_from(dd, Some("  ")), PathBuf::from("/data/gcal-sa.json"));
        assert_eq!(key_path_from(dd, Some("/secrets/k.json")), PathBuf::from("/secrets/k.json"));
    }

    const EVENTS_JSON: &str = r#"{"items":[
      {"status":"confirmed","summary":"讀書會","start":{"dateTime":"2026-10-25T09:30:00+08:00"},"end":{"dateTime":"2026-10-25T10:00:00+08:00"},"location":"光點路會場"},
      {"status":"confirmed","summary":"範例展覽","start":{"date":"2026-10-30"},"end":{"date":"2026-11-02"}},
      {"status":"cancelled","summary":"取消的","start":{"dateTime":"2026-10-24T09:00:00+08:00"},"end":{"dateTime":"2026-10-24T10:00:00+08:00"}},
      {"status":"confirmed","start":{"dateTime":"2026-10-23T10:30:00+08:00"},"end":{"dateTime":"2026-10-23T12:00:00+08:00"}}
    ],"nextPageToken":"p2"}"#;

    const HOLIDAYS_JSON: &str = r#"{"items":[
      {"summary":"台灣光復節 補假","description":"國定假日","start":{"date":"2026-10-26"},"end":{"date":"2026-10-27"}},
      {"summary":"冬至","description":"假日節慶\n如要隱藏假日節慶…","start":{"date":"2026-12-22"},"end":{"date":"2026-12-23"}},
      {"summary":"農曆春節 厂礼拜","description":"國定假日","start":{"date":"2027-02-09"},"end":{"date":"2027-02-10"}}
    ]}"#;

    #[test]
    fn parse_events_normalises_and_returns_the_next_page() {
        let (ev, next) = parse_events(EVENTS_JSON, false).unwrap();
        let titles: Vec<&str> = ev.iter().map(|e| e.summary.as_str()).collect();
        assert_eq!(titles, ["（無標題）", "讀書會", "範例展覽"], "start order, cancelled dropped, untitled named");
        assert_eq!(next.as_deref(), Some("p2"));
        assert!(ev.iter().all(|e| !e.day_off), "an ordinary calendar has no days off");
        assert!(parse_events("not json", false).is_err());
    }

    #[test]
    fn holiday_feed_marks_days_off_and_repairs_the_garbled_name() {
        let (ev, next) = parse_events(HOLIDAYS_JSON, true).unwrap();
        assert_eq!(next, None);
        assert!(ev[0].day_off, "國定假日 is a day off");
        assert!(!ev[1].day_off, "假日節慶 is not");
        assert_eq!(ev[2].summary, "農曆春節 補假", "厂礼拜 shown as 補假");
        assert_eq!(holiday_line(&ev[0]), "10/26（一）台灣光復節 補假（放假）");
        assert_eq!(holiday_line(&ev[1]), "12/22（二）冬至（節慶，不放假）");
    }

    #[test]
    fn freshness_keys_on_the_last_attempt() {
        let n = now();
        assert!(needs_refresh(None, n, FRESH_FOR));
        assert!(!needs_refresh(Some(n - chrono::Duration::seconds(30)), n, FRESH_FOR));
        assert!(needs_refresh(Some(n - chrono::Duration::seconds(60)), n, FRESH_FOR));
        assert!(needs_refresh(Some(n + chrono::Duration::seconds(5)), n, FRESH_FOR), "clock moved back");
        assert!(!needs_refresh(Some(n - chrono::Duration::hours(3)), n, HOLIDAY_FRESH_FOR));
    }

    #[test]
    fn a_failed_fetch_is_retried_soon_with_backoff_not_after_a_whole_window() {
        let n = now();
        let day = HOLIDAY_FRESH_FOR;
        // Healthy: the window as before.
        assert_eq!(retry_window(day, 0), day);
        assert_eq!(retry_window(FRESH_FOR, 0), FRESH_FOR);
        // Failing: 15 min, doubling, never past the healthy window.
        assert_eq!(retry_window(day, 1), RETRY_FIRST);
        assert_eq!(retry_window(day, 2), RETRY_FIRST * 2);
        assert_eq!(retry_window(day, 3), RETRY_FIRST * 4);
        assert_eq!(retry_window(day, 10), day, "capped at the healthy window");
        assert_eq!(retry_window(day, u32::MAX), day, "no overflow");
        // A 60 s calendar is never slowed down by a failure.
        assert_eq!(retry_window(FRESH_FOR, 1), FRESH_FOR);
        assert_eq!(retry_window(FRESH_FOR, 7), FRESH_FOR);

        let mut c = taiwan();
        c.attempted_at = Some(n - chrono::Duration::minutes(16));
        c.last_error = Some("逾時".into());
        c.last_error_at = c.attempted_at;
        c.failures = 1;
        assert!(is_due(&spec("台灣節日", &[], true), Some(&c), n), "retried after 15 min, not 24 h");
        c.attempted_at = Some(n - chrono::Duration::minutes(10));
        assert!(!is_due(&spec("台灣節日", &[], true), Some(&c), n), "not hammered either");
        // A copy written before `failures` existed: an error on file counts as one.
        c.failures = 0;
        c.attempted_at = Some(n - chrono::Duration::minutes(16));
        assert!(is_due(&spec("台灣節日", &[], true), Some(&c), n), "old copy with an error retried soon");
        // Healthy holiday copy: still once a day.
        let ok = taiwan();
        assert!(!is_due(&spec("台灣節日", &[], true), Some(&ok), ok.attempted_at.unwrap() + chrono::Duration::hours(3)));
        assert!(is_due(&spec("台灣節日", &[], true), None, n));
        // Only an error *after* the last success means failing: one recorded
        // at the same instant as the success is not.
        let mut same = taiwan();
        same.attempted_at = Some(n - chrono::Duration::minutes(16));
        same.synced_at = same.attempted_at;
        same.last_error_at = same.attempted_at;
        same.last_error = Some("舊".into());
        assert!(!is_due(&spec("台灣節日", &[], true), Some(&same), n), "error not after the success = healthy");
    }

    #[test]
    fn failures_count_up_on_error_and_reset_on_success() {
        let mut c = taiwan();
        note_attempt(&mut c, false);
        note_attempt(&mut c, false);
        assert_eq!(c.failures, 2);
        note_attempt(&mut c, true);
        assert_eq!(c.failures, 0);
        c.failures = u32::MAX;
        note_attempt(&mut c, false);
        assert_eq!(c.failures, u32::MAX, "saturates");
        // Older files have no `failures` field.
        let raw = r#"{"name":"x","id":"y","synced_at":null,"events":[],"last_error":null,"last_error_at":null}"#;
        let old: CalendarCache = serde_json::from_str(raw).unwrap();
        assert_eq!(old.failures, 0);
    }

    #[test]
    fn due_and_record_use_the_backoff() {
        // Call-site guard: the refresh loop must decide with `is_due`, and
        // `record` must count the attempt, or the backoff above is dead code.
        let src = include_str!("mod.rs");
        let body = src.split(&["#[cfg", "(test)]"].concat()).next().unwrap();
        let fn_body = |name: &str| -> String {
            let start = body.find(&format!("fn {name}(")).unwrap_or_else(|| panic!("fn {name} missing"));
            let rest = &body[start..];
            let end = rest.find("\n}\n").unwrap();
            rest[..end].lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
        };
        let due_src = fn_body("due");
        assert!(due_src.contains(&["is_", "due("].concat()), "due() must use is_due");
        assert!(!due_src.contains(&["needs_", "refresh("].concat()), "due() must not bypass the backoff");
        let rec = fn_body("record");
        assert!(rec.contains(&["note_", "attempt(c, true)"].concat()), "success must reset");
        assert!(rec.contains(&["note_", "attempt(c, false)"].concat()), "failure must count");
    }

    #[test]
    fn every_agent_sees_a_calendar_unless_it_is_restricted() {
        assert!(visible_to(&spec("家族", &[], false), "看見"));
        let private = spec("個人", &["總管"], false);
        assert!(visible_to(&private, "總管"));
        assert!(!visible_to(&private, "小綠隊"));
    }

    #[test]
    fn a_turn_carries_three_days_days_off_within_a_week_and_the_full_list_first_time() {
        let (f, t) = (family(), taiwan());
        let b = compose_turn_block(&[&f], &[&t], now(), &tz(), None, false);
        let s = &b.text;
        assert!(s.contains("今天起 3 天：\n10/23（五）19:00–20:00 晚餐\n10/25（日）09:30–10:00 讀書會\n7 天內放假"), "{s}");
        assert!(s.contains("7 天內放假：10/26（一）台灣光復節 補假（放假）\n"), "{s}");
        assert!(!s.contains("行憲紀念日"), "a day off two months out is not news: {s}");
        assert!(s.contains("14 天內（3 筆行程）：\n"), "{s}");
        assert!(s.contains("10/25（日）台灣光復節（節慶，不放假）\n"), "observances appear in the full list: {s}");
        assert!(s.contains("10/27（二）10:00–11:00 會議\n"), "{s}");
        assert!(!s.contains("很久以後"), "beyond 14 days stays out: {s}");
        assert!(b.full_hash.is_some());
        let slice_part = s.split("7 天內放假").next().unwrap();
        assert!(!slice_part.contains("會議"), "day 5 is not in the 3-day slice: {s}");
    }

    #[test]
    fn an_unchanged_full_list_becomes_one_line_until_it_changes_or_goes_old() {
        let (f, t) = (family(), taiwan());
        let first = compose_turn_block(&[&f], &[&t], now(), &tz(), None, false);
        let seen = Some((first.full_hash.unwrap(), now()));
        let again = compose_turn_block(&[&f], &[&t], now() + chrono::Duration::minutes(5), &tz(), seen, false);
        assert_eq!(again.full_hash, None);
        assert!(again.text.contains("14 天內共 3 筆行程，和之前給你的完整清單相同，這次不重列"), "{}", again.text);
        assert!(again.text.contains("今天起 3 天：\n10/23（五）19:00–20:00 晚餐"), "the slice is always there");
        // Changed → full again.
        let mut changed = family();
        changed.events.push(timed("2026-10-28T09:00:00+08:00", "2026-10-28T10:00:00+08:00", "新加的"));
        let after_change = compose_turn_block(&[&changed], &[&t], now() + chrono::Duration::minutes(5), &tz(), seen, false);
        assert!(after_change.full_hash.is_some() && after_change.text.contains("新加的"));
        // Old → full again even if unchanged.
        let later = compose_turn_block(&[&f], &[&t], now() + FULL_REPEAT_AFTER, &tz(), seen, false);
        assert!(later.full_hash.is_some(), "a session may have lost the old copy");
        // Cron forces it.
        let cron = compose_turn_block(&[&f], &[&t], now(), &tz(), seen, true);
        assert!(cron.full_hash.is_some());
    }

    #[test]
    fn a_failed_refresh_is_announced_with_the_age_of_the_data() {
        let mut f = family();
        f.last_error = Some("events 403: disabled".into());
        f.last_error_at = Some(at("2026-10-23T08:00:00Z"));
        let b = compose_turn_block(&[&f], &[], now(), &tz(), None, false);
        assert!(b.text.contains("⚠ 家族 最近一次更新失敗（10/23 16:00）：events 403: disabled。以下是 10/23 15:59 的資料，可能已過時。"), "{}", b.text);
        let never = CalendarCache::empty(&spec("家族", &[], false));
        let b = compose_turn_block(&[&never], &[], now(), &tz(), None, false);
        assert!(b.text.contains("⚠ 家族 還沒讀到任何資料。"), "{}", b.text);
        assert_eq!(compose_turn_block(&[], &[], now(), &tz(), None, false), TurnBlock::default());
    }

    #[test]
    fn two_calendars_are_labelled() {
        let f = family();
        let mut p = copy("個人", false, vec![timed("2026-10-24T08:00:00+08:00", "2026-10-24T09:00:00+08:00", "跑步")], "2026-10-23T07:59:00Z");
        p.name = "個人".into();
        let b = compose_turn_block(&[&f, &p], &[], now(), &tz(), None, false);
        assert!(b.text.contains("［個人］10/24（六）08:00–09:00 跑步"), "{}", b.text);
        assert!(b.text.contains("［家族］10/23（五）19:00–20:00 晚餐"), "{}", b.text);
    }

    #[test]
    fn cal_markers_parse_and_refuse_with_reasons() {
        let (cleaned, q, rej) = extract_cal_markers(
            "我查一下。\n[KAGE_CAL: 2026-11-01, 2026-11-30]\n[KAGE_CAL: 2026/12/01~2026/12/31, cal=台灣節日]\n  [KAGE_CAL: 2026-12-31, 2026-12-01]\n[KAGE_CAL: 下週]\n",
        );
        assert_eq!(cleaned, "我查一下。");
        assert_eq!(
            q,
            vec![
                CalQuery { from: d("2026-11-01"), to: d("2026-11-30"), cal: None },
                CalQuery { from: d("2026-12-01"), to: d("2026-12-31"), cal: Some("台灣節日".into()) },
            ]
        );
        assert_eq!(rej.len(), 2);
        assert!(rej[0].contains("結束日早於開始日"), "{rej:?}");
        assert!(rej[1].contains("[KAGE_CAL: 2026-11-01, 2026-11-30]"), "a refusal teaches the syntax: {rej:?}");
        let (_, _, too_long) = extract_cal_markers("[KAGE_CAL: 2026-01-01, 2027-12-31]");
        assert!(too_long[0].contains("最多查 400 天"));
        let mentioned = "你可以寫 [KAGE_CAL: 2026-11-01, 2026-11-30] 來查。";
        assert_eq!(extract_cal_markers(mentioned).0, mentioned, "mid-sentence mention is text");
        let many = (1..=5).map(|i| format!("[KAGE_CAL: 2026-11-0{i}, 2026-11-0{i}]")).collect::<Vec<_>>().join("\n");
        let (_, q, rej) = extract_cal_markers(&many);
        assert_eq!(q.len(), MAX_QUERIES_PER_REPLY);
        assert_eq!(rej.len(), 2);
    }

    #[test]
    fn a_range_renders_inclusive_days_with_weekdays() {
        let f = family();
        let s = render_calendar_range("家族", false, &f.events, d("2026-10-25"), d("2026-10-27"), &tz());
        assert_eq!(
            s,
            "【家族】10/25（日）～10/27（二）（2 筆）\n10/25（日）09:30–10:00 讀書會\n10/27（二）10:00–11:00 會議\n"
        );
        let t = taiwan();
        let s = render_calendar_range("台灣節日", true, &t.events, d("2026-12-01"), d("2026-12-31"), &tz());
        assert!(s.contains("12/25（五）行憲紀念日（放假）"), "{s}");
        let none = render_calendar_range("家族", false, &f.events, d("2026-12-01"), d("2026-12-02"), &tz());
        assert!(none.ends_with("（0 筆）\n（沒有）\n"), "{none}");
    }

    #[test]
    fn the_followup_carries_the_draft_the_results_and_the_single_round_rule() {
        let f = build_query_followup("先說結論。", "【家族】…");
        assert!(f.starts_with("先說結論。\n\n[系統：你用 [KAGE_CAL] 查的行事曆如下"));
        assert!(f.contains("不要再用 [KAGE_CAL]"));
        assert!(f.ends_with("【家族】…"));
        assert_eq!(strip_cal_markers("答案\n[KAGE_CAL: 2026-11-01, 2026-11-02]"), "答案");
    }

    #[test]
    fn the_shared_rules_say_through_kage_only_and_read_only() {
        let s = capability_text(&["家族".to_string(), "台灣節日".to_string()], None);
        for needle in [
            "不要自己呼叫 Google Calendar API",
            "不要讀金鑰或 calendar/ 底下的檔案",
            "所以要說「按確認就會加進去」，不要說已經加好",
            "[KAGE_CAL_DEL: ref=#代號]",
            "要說「按確認就會刪掉」，不要說已經刪了",
            "[KAGE_CAL_EDIT: ref=#代號, at=2026-10-30 15:00, until=2026-10-31 11:00, where=地點, title=標題]",
            "不要用刪掉再新增來改",
            "[KAGE_CAL_ADD: at=2026-10-30 14:00, until=15:30, where=地點, title=標題]",
            "[KAGE_CAL: 2026-11-01, 2026-11-30]",
            "今天起 3 天",
            "星期以行事曆上標的為準",
            "你看得到的日曆：家族、台灣節日。",
        ] {
            assert!(s.contains(needle), "missing {needle:?} in:\n{s}");
        }
        assert!(!s.contains("kage 會自動提醒"), "no reminders configured → no promise");
        let r = crate::config::schema::CalendarRemindersSpec {
            post_to: "Jobs".into(),
            digest_at: "21:00".into(),
            before_minutes: 60,
        };
        let s = capability_text(&["家族".to_string()], Some(&r));
        assert!(
            s.contains("kage 會自動提醒：每晚 21:00 在 Jobs 貼「明天行程」，每個有時間的行程開始前 60 分鐘再提醒一次。"),
            "{s}"
        );
        assert!(s.contains("行程本身不用你另外排提醒"), "so agents do not double-book: {s}");
        assert!(s.contains("[KAGE_SCHEDULE: at=…, for=#代號, say=…]"), "{s}");
        assert!(s.contains("行程改期或刪除時，kage 會請模型判斷"), "{s}");
    }


    #[test]
    fn add_markers_parse_timed_all_day_and_refuse_with_reasons() {
        let (cleaned, adds, rej) = extract_add_markers(
            "好，幫你排。\n[KAGE_CAL_ADD: at=2026-10-30 14:00, until=15:30, where=光點路會場, title=小綠隊例會，帶會議資料]\n[KAGE_CAL_ADD: date=2026-10-30~2026-11-01, cal=家族, title=範例展覽]\n[KAGE_CAL_ADD: at=2026-10-31 09:00, title=沒寫結束]\n[KAGE_CAL_ADD: at=2026-10-31 09:00, date=2026-10-31, title=兩個都寫]\n[KAGE_CAL_ADD: at=2026-10-31 09:00, until=08:00, title=倒過來]\n[KAGE_CAL_ADD: at=下週, title=x]\n[KAGE_CAL_ADD: at=2026-10-31 09:00]\n",
            &tz(),
        );
        assert_eq!(cleaned, "好，幫你排。");
        assert_eq!(adds.len(), 3);
        assert_eq!(adds[0].event.start, "2026-10-30T14:00:00+08:00");
        assert_eq!(adds[0].event.end, "2026-10-30T15:30:00+08:00");
        assert_eq!(adds[0].event.summary, "小綠隊例會，帶會議資料", "title keeps its commas");
        assert_eq!(adds[0].event.location.as_deref(), Some("光點路會場"));
        assert_eq!(adds[0].cal, None);
        assert!(adds[1].event.all_day);
        assert_eq!((adds[1].event.start.as_str(), adds[1].event.end.as_str()), ("2026-10-30", "2026-11-02"), "end is exclusive");
        assert_eq!(adds[1].cal.as_deref(), Some("家族"));
        assert_eq!(adds[2].event.end, "2026-10-31T10:00:00+08:00", "no until = one hour");
        assert_eq!(rej.len(), 4, "{rej:?}");
        assert!(rej[0].contains("擇一"), "{rej:?}");
        assert!(rej[1].contains("結束時間要晚於開始時間"), "{rej:?}");
        assert!(rej[2].contains("看不懂 at=下週"), "{rej:?}");
        assert!(rej[3].contains("少了 title="), "{rej:?}");
        let mentioned = "可以用 [KAGE_CAL_ADD: at=…, title=…] 加行程";
        assert_eq!(extract_add_markers(mentioned, &tz()).0, mentioned, "mid-sentence is text");
    }

    #[test]
    fn the_insert_body_is_google_shaped() {
        let timed_e = timed("2026-10-30T14:00:00+08:00", "2026-10-30T15:30:00+08:00", "例會");
        let b = insert_body(&timed_e, "由 kage 新增");
        assert_eq!(b["start"]["dateTime"], "2026-10-30T14:00:00+08:00");
        assert_eq!(b["start"]["timeZone"], "Asia/Taipei");
        assert_eq!(b["summary"], "例會");
        assert_eq!(b["description"], "由 kage 新增");
        assert!(b.get("location").is_none());
        let mut whole = holiday("2026-10-30", "2026-11-02", "範例展覽", false);
        whole.location = Some("港城".into());
        let b = insert_body(&whole, "x");
        assert_eq!(b["start"]["date"], "2026-10-30");
        assert_eq!(b["end"]["date"], "2026-11-02");
        assert_eq!(b["location"], "港城");
        assert!(b["start"].get("dateTime").is_none());
    }

    #[test]
    fn a_proposal_is_answered_once() {
        let mut p = Proposal {
            id: "1".into(),
            kind: ProposalKind::Add,
            calendar: "家族".into(),
            event: timed("2026-10-30T14:00:00+08:00", "2026-10-30T15:00:00+08:00", "例會"),
            before: None,
            proposed_by: "小綠隊".into(),
            created_at: now(),
            status: ProposalStatus::Pending,
        };
        assert_eq!(
            proposal_text(&p, &tz()),
            "📅 要加到「家族」日曆嗎？\n10/30（五）14:00–15:00 例會\n（小綠隊 提議；按 ✅ 才會寫進 Google 日曆）"
        );
        assert!(advance(&mut p, ProposalStatus::Adding).is_ok());
        assert_eq!(advance(&mut p, ProposalStatus::Adding), Err("正在寫入中，稍等一下"), "a second press waits");
        assert!(advance(&mut p, ProposalStatus::Pending).is_ok(), "a failed write goes back to pending");
        assert!(advance(&mut p, ProposalStatus::Adding).is_ok());
        assert!(advance(&mut p, ProposalStatus::Added { event_id: "g".into(), by: "管理員".into() }).is_ok());
        assert_eq!(advance(&mut p, ProposalStatus::Adding), Err("這筆已經加進日曆了"), "never written twice");
        let mut q = p.clone();
        q.status = ProposalStatus::Pending;
        assert!(advance(&mut q, ProposalStatus::Declined { by: "小藍".into() }).is_ok());
        assert_eq!(advance(&mut q, ProposalStatus::Adding), Err("這筆已經取消了"));
        let raw = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<Proposal>(&raw).unwrap(), p, "kept on disk across restarts");
    }

    #[test]
    fn calendar_buttons_round_trip_and_stay_short() {
        for cb in [CalendarCallback::Add("1761211200000".into()), CalendarCallback::Decline("1761211200001".into())] {
            let data = cb.to_data();
            assert!(data.len() <= 64, "Telegram callback limit");
            assert_eq!(CalendarCallback::from_data(&data), Some(cb));
        }
        assert_eq!(CalendarCallback::from_data("cal+:"), None);
        assert_eq!(CalendarCallback::from_data("jdl"), None);
    }

    /// Call sites: Google's success is the only trigger for the copy, the
    /// pipeline hands proposals out instead of writing, the runner posts the
    /// buttons after the reply and routes presses before the owner-only wall.
    #[test]
    fn writes_go_through_the_button_and_refresh_only_after_google_said_yes() {
        let body = body_of(include_str!("mod.rs"));
        let fn_at = |sig: &str| -> &str {
            let f = &body[body.find(sig).unwrap_or_else(|| panic!("{sig} exists"))..];
            &f[..f[1..].find("\n}\n").map(|i| i + 1).unwrap_or(f.len())]
        };
        let confirm = fn_at("pub async fn confirm(");
        assert!(confirm.contains("ProposalKind::Delete) => confirm_delete("), "deletions take their own path");
        let add = fn_at("async fn confirm_add(");
        let insert = add.find(&format!("{}(&token", "insert_event")).expect("writes via the API");
        let ok_arm = add.find("Ok(event_id) =>").expect("success arm");
        let refresh = add.find(&format!("{}(&spec.name)", "refresh_calendar_now")).expect("re-reads after");
        assert!(insert < ok_arm && ok_arm < refresh, "insert → success → re-read, never before");
        let del = fn_at("async fn confirm_delete(");
        let delete = del.find(&format!("{}(&token", "delete_event")).expect("deletes via the API");
        let ok_del = del.find("Ok(WriteStep::Done) =>").expect("success arm");
        let refresh_del = del[ok_del..]
            .find(&format!("{}(&spec.name)", "refresh_calendar_now"))
            .expect("re-reads after success");
        assert!(delete < ok_del, "delete → success → re-read");
        assert!(
            !del[..delete].contains(&format!("{}(", "refresh_calendar_now")),
            "never re-read before the write: {refresh_del}"
        );
        for f in [confirm, add, del] {
            assert!(!f.contains("caches.write()"), "the copy is never patched locally");
        }

        let pipeline = body_of(include_str!("../bot/pipeline.rs"));
        let strip = pipeline.find(&format!("calendar::{}(&response.text", "extract_add_markers")).expect("markers stripped");
        let reg = pipeline.find(&format!("calendar::{}(&target.handle.name", "register_proposals")).expect("proposals kept");
        assert!(strip < reg);
        assert!(!pipeline.contains(&format!("calendar::{}(", "confirm")), "the pipeline never writes");

        let runner = body_of(include_str!("../bot/teloxide_runner.rs"));
        let after_match = runner.find(&format!("{}(&bot, msg.chat.id.0, calendar_thread", "send_calendar_proposals")).expect("buttons posted");
        let concluded = runner[after_match..].find("if turn_concluded").map(|i| i + after_match).expect("inside the turn tail");
        assert!(after_match < concluded);
        let routed = runner.find(&format!("calendar::CalendarCallback::{}(data)", "from_data")).expect("presses routed");
        let wall = runner.find("// Owner-only gate for the admin callbacks below").expect("owner wall exists");
        assert!(routed < wall, "any family member may answer, so the route is before the owner-only wall");

        let reply = body_of(include_str!("../bot/agent_reply.rs"));
        assert!(reply.contains(&format!("calendar::{}(", "extract_add_markers")), "no button elsewhere → stripped");
    }

    #[test]
    fn rules_and_card_say_when_to_propose_not_only_how() {
        let names = vec!["家族".to_string()];
        let full = capability_text(&names, None);
        assert!(full.contains("什麼時候提"), "{full}");
        assert!(full.contains("同一則回覆就主動用 [KAGE_CAL_ADD] 提議"), "{full}");
        assert!(full.contains("不要重複提"), "{full}");
        assert!(card_text().contains("一確定就提議 [KAGE_CAL_ADD"), "{}", card_text());
    }


    #[test]
    fn a_linked_event_is_same_moved_gone_or_unknown() {
        let mut e = timed("2026-12-16T15:00:00+08:00", "2026-12-18T11:00:00+08:00", "住宿");
        e.id = Some("g1".into());
        let link = EventLink::to("家族", &e).expect("has an id");
        assert!(EventLink::to("家族", &timed("2026-12-16T15:00:00+08:00", "2026-12-18T11:00:00+08:00", "x")).is_none());
        let mut c = copy("家族", false, vec![e.clone()], "2026-12-11T07:59:00Z");
        c.window_from = Some(at("2026-12-04T00:00:00Z"));
        c.window_to = Some(at("2027-06-09T00:00:00Z"));
        assert_eq!(link_state(&link, &c, &tz()), LinkState::Same);
        let mut retitled = e.clone();
        retitled.summary = "住宿（改名）".into();
        c.events = vec![retitled];
        assert_eq!(link_state(&link, &c, &tz()), LinkState::Same, "only time matters");
        let mut later = e.clone();
        later.start = "2026-12-17T15:00:00+08:00".into();
        c.events = vec![later.clone()];
        assert_eq!(link_state(&link, &c, &tz()), LinkState::Moved(later));
        c.events = vec![];
        assert_eq!(link_state(&link, &c, &tz()), LinkState::Gone, "missing inside the window");
        c.window_to = Some(at("2026-12-13T00:00:00Z"));
        assert_eq!(link_state(&link, &c, &tz()), LinkState::Unknown, "outside the window: cannot tell");
        c.synced_at = None;
        assert_eq!(link_state(&link, &c, &tz()), LinkState::Unknown, "never fetched");
    }

    /// The calendar loop hands every pass to the linked-reminder runner and
    /// keeps polling every minute while a change settles.
    #[test]
    fn the_background_loop_runs_the_link_pass_and_polls_while_it_waits() {
        let body = body_of(include_str!("mod.rs"));
        let init = &body[body.find("pub fn init(").expect("init exists")..];
        let run = init.find(&format!("{}.get()", "LINK_RUNNER")).expect("link pass run by the loop");
        let remind = init.find(&format!("{}(Utc::now()).await", "run_reminders")).expect("reminders run");
        assert!(remind < run, "after the copy is refreshed and reminders are out");
        assert!(init.contains(&format!("has_pending(rt) || {}", "links_waiting")), "poll every minute while settling");
        let main = include_str!("../main.rs");
        assert!(main.contains(&format!("calendar::{}(", "set_link_runner")), "the daemon sets the runner");
        assert!(main.contains(&format!("sched.{}().await", "reconcile_linked")), "…to the scheduler's pass");
    }


    #[test]
    fn edit_markers_name_the_event_and_only_what_changes() {
        let code = event_ref("g1");
        let text = format!(
            "改一下：\n[KAGE_CAL_EDIT: ref=#{code}, at=2026-12-16 15:00, until=2026-12-18 11:00, title=住宿｜藍天會館，2晚]\n[KAGE_CAL_EDIT: ref=#{code}, where=新地點]\n[KAGE_CAL_EDIT: ref=#{code}]\n[KAGE_CAL_EDIT: at=2026-12-16 15:00]\n[KAGE_CAL_EDIT: ref=#{code}, date=2026-12-16, at=2026-12-16 15:00]\n句中的 [KAGE_CAL_EDIT: ref=#{code}, title=x] 不算"
        );
        let (cleaned, edits, rejects) = extract_edit_markers(&text);
        assert_eq!(edits.len(), 2, "{rejects:?}");
        assert_eq!(edits[0].title.as_deref(), Some("住宿｜藍天會館，2晚"), "title last, commas kept");
        assert_eq!(edits[0].until.as_deref(), Some("2026-12-18 11:00"));
        assert_eq!(edits[1].place.as_deref(), Some("新地點"));
        assert_eq!(edits[1].at, None);
        assert_eq!(rejects.len(), 3, "{rejects:?}");
        assert!(rejects[0].contains("沒有要改的內容"));
        assert!(rejects[1].contains("ref=#代號"));
        assert!(rejects[2].contains("擇一"));
        assert!(cleaned.contains("句中的"), "{cleaned}");
    }

    #[test]
    fn an_edit_keeps_the_event_and_its_length_unless_told() {
        let mut stay = timed("2026-12-16T15:00:00+08:00", "2026-12-18T11:00:00+08:00", "住宿");
        stay.id = Some("g1".into());
        stay.creator = Some("kage@sa".into());
        let req = |f: fn(&mut EditRequest)| {
            let mut r = EditRequest { code: event_ref("g1"), ..Default::default() };
            f(&mut r);
            r
        };
        let moved = apply_edit(&stay, &req(|r| r.at = Some("2026-12-17 15:00".into())), &tz()).unwrap();
        assert_eq!((moved.start.as_str(), moved.end.as_str()), ("2026-12-17T15:00:00+08:00", "2026-12-19T11:00:00+08:00"), "length kept");
        assert_eq!((moved.id.as_deref(), moved.creator.as_deref()), (Some("g1"), Some("kage@sa")), "same event");
        let ends = apply_edit(&stay, &req(|r| r.until = Some("2026-12-18 12:00".into())), &tz()).unwrap();
        assert_eq!((ends.start.as_str(), ends.end.as_str()), ("2026-12-16T15:00:00+08:00", "2026-12-18T12:00:00+08:00"));
        let same_day = apply_edit(&stay, &req(|r| { r.at = Some("2026-12-16 15:00".into()); r.until = Some("15:30".into()); }), &tz()).unwrap();
        assert_eq!(same_day.end, "2026-12-16T15:30:00+08:00");
        let whole = apply_edit(&stay, &req(|r| r.date = Some("2026-12-16~2026-12-17".into())), &tz()).unwrap();
        assert!(whole.all_day && whole.start == "2026-12-16" && whole.end == "2026-12-18");
        let renamed = apply_edit(&stay, &req(|r| { r.title = Some("住宿｜藍天".into()); r.place = Some("南區".into()); }), &tz()).unwrap();
        assert_eq!((renamed.summary.as_str(), renamed.location.as_deref(), renamed.start.as_str()), ("住宿｜藍天", Some("南區"), stay.start.as_str()));
        assert!(apply_edit(&stay, &req(|r| r.until = Some("14:00".into())), &tz()).unwrap_err().contains("晚於開始"), "HH:MM lands on the start's day");
        assert!(apply_edit(&stay, &req(|r| r.title = Some("住宿".into())), &tz()).unwrap_err().contains("跟原本一樣"));
    }

    #[test]
    fn the_patch_switches_time_forms_cleanly() {
        let timed_ev = timed("2026-12-16T15:00:00+08:00", "2026-12-16T16:00:00+08:00", "x");
        let mut day = holiday("2026-12-16", "2026-12-17", "x", false);
        day.location = None;
        let b = patch_body(&timed_ev, &day);
        assert_eq!(b["start"]["date"], "2026-12-16");
        assert!(b["start"]["dateTime"].is_null() && b["start"].get("dateTime").is_some(), "explicit null clears the other form");
        let mut with_place = timed_ev.clone();
        with_place.location = Some("南區".into());
        let b = patch_body(&day, &with_place);
        assert_eq!(b["start"]["dateTime"], "2026-12-16T15:00:00+08:00");
        assert_eq!(b["start"]["timeZone"], "Asia/Taipei");
        assert!(b["start"]["date"].is_null());
        assert_eq!(b["location"], "南區");
        let b = patch_body(&with_place, &timed_ev);
        assert_eq!(b["location"], "", "a removed place is cleared");
    }

    #[test]
    fn an_edit_shows_before_and_after_and_is_answered_once() {
        let mut before = timed("2026-12-16T15:00:00+08:00", "2026-12-18T11:00:00+08:00", "住宿");
        before.id = Some("g1".into());
        let mut after = before.clone();
        after.start = "2026-12-17T15:00:00+08:00".into();
        after.end = "2026-12-19T11:00:00+08:00".into();
        let mut p = Proposal {
            id: "9e0".into(),
            kind: ProposalKind::Edit,
            calendar: "家族".into(),
            event: after,
            before: Some(before),
            proposed_by: "旅遊".into(),
            created_at: now(),
            status: ProposalStatus::Pending,
        };
        assert_eq!(
            proposal_text(&p, &tz()),
            "✏️ 要修改「家族」日曆的這筆嗎？\n原本：12/16（三）15:00–12/18（五）11:00 住宿\n改成：12/17（四）15:00–12/19（六）11:00 住宿\n（旅遊 提議；按 ✅ 才會改 Google 日曆）"
        );
        assert!(advance(&mut p, ProposalStatus::Editing).is_ok());
        assert_eq!(advance(&mut p, ProposalStatus::Editing), Err("正在寫入中，稍等一下"));
        assert!(advance(&mut p, ProposalStatus::Edited { by: "管理員".into() }).is_ok());
        assert_eq!(advance(&mut p, ProposalStatus::Editing), Err("這筆已經改好了"));
        let old = r#"{"id":"1","calendar":"家族","event":{"start":"2030-01-02","end":"2030-01-03","all_day":true,"summary":"x"},"proposed_by":"旅遊","created_at":"2030-01-01T00:00:00Z","status":{"state":"pending"}}"#;
        let read: Proposal = serde_json::from_str(old).unwrap();
        assert_eq!((read.kind, read.before), (ProposalKind::Add, None));
    }

    /// Call-site guards: Google patches before kage records and re-reads,
    /// the pipeline proposes edits on the same buttons, cron strips them.
    #[test]
    fn edits_patch_the_same_event_then_re_read() {
        let body = body_of(include_str!("mod.rs"));
        let f = &body[body.find("async fn confirm_edit(").expect("edit path")..];
        let f = &f[..f[1..].find("\n}\n").map(|i| i + 1).unwrap()];
        let patch = f.find(&format!("{}(&token, &spec.id, &event_id", "patch_event")).expect("patches by id");
        let ok = f.find("Ok(WriteStep::Done) =>").expect("success arm");
        assert!(f[ok..].contains(&format!("{}(&spec.name)", "refresh_calendar_now")), "re-reads after success");
        assert!(patch < ok);
        assert!(!f[..patch].contains(&format!("{}(", "refresh_calendar_now")), "never re-read before the write");
        assert!(!f.contains("caches.write()"), "never patched locally");
        assert!(body.contains(&format!("ProposalKind::Edit) => {}(", "confirm_edit")), "routed");
        let pipeline = body_of(include_str!("../bot/pipeline.rs"));
        let dels = pipeline.find(&format!("calendar::{}(&add_cleaned)", "extract_del_markers")).expect("dels");
        let edits = pipeline.find(&format!("calendar::{}(&del_cleaned)", "extract_edit_markers")).expect("edits after dels");
        let reg = pipeline.find(&format!("calendar::{}(&target.handle.name, cal_edits", "register_edits")).expect("resolved for this agent");
        let merged = pipeline.find(&format!("calendar_proposals.{}(edit_proposals)", "extend")).expect("same buttons");
        assert!(dels < edits && edits < reg && reg < merged);
        let reply = body_of(include_str!("../bot/agent_reply.rs"));
        assert!(reply.contains(&format!("calendar::{}(&text)", "extract_edit_markers")), "stripped where there are no buttons");
    }


    #[test]
    fn planned_notices_follow_the_rules_that_post_them() {
        let nine = chrono::NaiveTime::from_hms_opt(21, 0, 0).unwrap();
        let hour = chrono::Duration::hours(1);
        let f = family(); // 晚餐 10/23 19:00, 讀書會 10/25 09:30, 會議 10/27 10:00, 很久以後 11/20
        let t = taiwan();
        let none: std::collections::HashSet<String> = Default::default();
        let p = planned_from(&[&f], &[&t], hour, nine, &none, None, now(), 7, &tz());
        let whats: Vec<String> = p.iter().map(|x| format!("{} {}", x.at.with_timezone(&tz()).format("%m/%d %H:%M"), x.what)).collect();
        assert!(whats.contains(&"10/23 18:00 開始前提醒：10/23（五）19:00–20:00 晚餐".to_string()), "{whats:#?}");
        assert!(whats.contains(&"10/25 08:30 開始前提醒：10/25（日）09:30–10:00 讀書會".to_string()), "{whats:#?}");
        assert!(whats.iter().any(|w| w.starts_with("10/24 21:00 明天 10/25（日）的行程（1 筆）")), "{whats:#?}");
        assert!(!whats.iter().any(|w| w.contains("很久以後")), "beyond 7 days: {whats:#?}");
        assert!(!whats.iter().any(|w| w.starts_with("10/23 21:00")), "tomorrow (10/24) has nothing: {whats:#?}");
        assert!(p.windows(2).all(|w| w[0].at <= w[1].at), "soonest first");
        // Already reminded → not promised again; tonight's digest already out → not either.
        let key = reminder_key(&f.events[0]);
        let done: std::collections::HashSet<String> = [key].into_iter().collect();
        let p2 = planned_from(&[&f], &[&t], hour, nine, &done, Some(now().with_timezone(&tz()).date_naive()), now(), 7, &tz());
        assert!(!p2.iter().any(|x| x.what.contains("晚餐")), "{p2:#?}");
    }


    fn with_id(mut e: Event, id: &str) -> Event {
        e.id = Some(id.into());
        e
    }

    #[test]
    fn an_event_code_is_short_stable_and_per_instance() {
        let a = event_ref("abc123");
        assert_eq!(a, event_ref("abc123"), "same id, same code");
        assert_eq!(a.len(), REF_LEN);
        assert!(a.bytes().all(|b| REF_ALPHABET.contains(&b)), "{a}");
        // Instances of one recurring event share a prefix, not a code.
        let x = event_ref("r3cur_20261024T020000Z");
        let y = event_ref("r3cur_20261031T020000Z");
        assert_ne!(x, y);
        let codes: std::collections::HashSet<String> = (0..500).map(|i| event_ref(&format!("ev{i}"))).collect();
        assert_eq!(codes.len(), 500, "no collisions in a realistic calendar");
    }

    #[test]
    fn agents_see_codes_the_family_does_not() {
        let e = with_id(timed("2026-10-23T19:00:00+08:00", "2026-10-23T20:00:00+08:00", "晚餐"), "g1");
        let code = event_ref("g1");
        assert_eq!(event_line_ref(&e, &tz()), format!("10/23（五）19:00–20:00 晚餐 #{code}"));
        assert_eq!(event_line_ref(&timed("2026-10-23T19:00:00+08:00", "2026-10-23T20:00:00+08:00", "晚餐"), &tz()),
            "10/23（五）19:00–20:00 晚餐", "no id, no code");
        let f = copy("家族", false, vec![e.clone()], "2026-10-23T07:59:00Z");
        let t = taiwan();
        let block = compose_turn_block(&[&f], &[&t], now(), &tz(), None, false);
        assert!(block.text.contains(&format!("晚餐 #{code}")), "the per-turn block: {}", block.text);
        let range = render_calendar_range("家族", false, &f.events, now().date_naive(), now().date_naive(), &tz());
        assert!(range.contains(&format!("#{code}")), "a [KAGE_CAL] answer: {range}");
        // What the family reads stays clean.
        let digest = digest_text(&[&f], &[&t], now() - chrono::Duration::days(1), &tz()).expect("an event tomorrow");
        assert!(digest.contains("晚餐") && !digest.contains('#'), "digest: {digest}");
        assert!(!reminder_text(&e, now(), &tz()).contains('#'));
        let prop = Proposal {
            id: "1".into(),
            kind: ProposalKind::Delete,
            calendar: "家族".into(),
            event: e,
            before: None,
            proposed_by: "旅遊".into(),
            created_at: now(),
            status: ProposalStatus::Pending,
        };
        assert!(!proposal_text(&prop, &tz()).contains('#'));
    }

    #[test]
    fn delete_markers_parse_and_refuse() {
        let code = event_ref("g1");
        let text = format!(
            "好，這兩筆刪掉：\n[KAGE_CAL_DEL: ref=#{code}]\n[KAGE_CAL_DEL: ref={}]\n[KAGE_CAL_DEL: ref=#0oil1]\n[KAGE_CAL_DEL: #{code}]\n句中提到 [KAGE_CAL_DEL: ref=#{code}] 不算",
            code.to_uppercase()
        );
        let (cleaned, dels, rejects) = extract_del_markers(&text);
        assert_eq!(dels, vec![DelRequest { code: code.clone() }, DelRequest { code: code.clone() }]);
        assert_eq!(rejects.len(), 2, "{rejects:?}");
        assert!(rejects[0].contains("不是行程代號"), "{rejects:?}");
        assert!(rejects[1].contains("ref=#代號"), "{rejects:?}");
        assert!(cleaned.contains("句中提到"), "a mention mid-sentence is prose: {cleaned}");
        assert!(!cleaned.lines().any(|l| l.trim_start().starts_with("[KAGE_CAL_DEL")), "{cleaned}");
        let many = (0..4).map(|i| format!("[KAGE_CAL_DEL: ref=#{}]", event_ref(&format!("e{i}")))).collect::<Vec<_>>().join("\n");
        let (_, dels, rejects) = extract_del_markers(&many);
        assert_eq!(dels.len(), MAX_DELS_PER_REPLY);
        assert_eq!(rejects.len(), 1);
    }

    #[test]
    fn a_code_resolves_to_exactly_one_event_never_by_title() {
        let a = with_id(timed("2026-10-27T10:00:00+08:00", "2026-10-27T11:00:00+08:00", "會議"), "ga");
        let b = with_id(timed("2026-10-28T10:00:00+08:00", "2026-10-28T11:00:00+08:00", "會議"), "gb");
        let no_id = timed("2026-10-29T10:00:00+08:00", "2026-10-29T11:00:00+08:00", "會議");
        let cals = vec![("家族".to_string(), vec![a.clone(), b.clone(), no_id])];
        let (cal, hit) = resolve_ref(&event_ref("gb"), &cals).unwrap();
        assert_eq!((cal, hit), ("家族", &b), "same title, the code decides");
        assert!(resolve_ref(&event_ref("gone"), &cals).unwrap_err().contains("找不到"));
        let twice = vec![("家族".to_string(), vec![a.clone()]), ("工作".to_string(), vec![a])];
        assert!(resolve_ref(&event_ref("ga"), &twice).unwrap_err().contains("不只一筆"));
    }

    #[test]
    fn a_deletion_is_answered_once_and_says_what_goes() {
        let e = with_id(timed("2026-10-27T10:00:00+08:00", "2026-10-27T11:00:00+08:00", "會議"), "ga");
        let mut p = Proposal {
            id: "9d0".into(),
            kind: ProposalKind::Delete,
            calendar: "家族".into(),
            event: e,
            before: None,
            proposed_by: "旅遊".into(),
            created_at: now(),
            status: ProposalStatus::Pending,
        };
        assert_eq!(
            proposal_text(&p, &tz()),
            "🗑 要從「家族」日曆刪掉這筆嗎？\n10/27（二）10:00–11:00 會議\n（旅遊 提議；按 ✅ 才會從 Google 日曆刪除）"
        );
        assert!(advance(&mut p, ProposalStatus::Deleting).is_ok());
        assert_eq!(advance(&mut p, ProposalStatus::Deleting), Err("正在寫入中，稍等一下"));
        assert!(advance(&mut p, ProposalStatus::Pending).is_ok(), "a failed delete goes back to pending");
        assert!(advance(&mut p, ProposalStatus::Deleting).is_ok());
        assert!(advance(&mut p, ProposalStatus::Deleted { by: "管理員".into() }).is_ok());
        assert_eq!(advance(&mut p, ProposalStatus::Deleting), Err("這筆已經刪掉了"));
        assert_eq!(
            event_url("family@group.calendar.google.com", "ga_1"),
            "https://www.googleapis.com/calendar/v3/calendars/family%40group.calendar.google.com/events/ga_1"
        );
    }

    #[test]
    fn proposals_saved_before_deletions_existed_still_read_as_additions() {
        let old = r#"[{"id":"1","calendar":"家族","event":{"start":"2030-01-02","end":"2030-01-03","all_day":true,"summary":"x"},"proposed_by":"旅遊","created_at":"2030-01-01T00:00:00Z","status":{"state":"pending"}}]"#;
        let list: Vec<Proposal> = serde_json::from_str(old).unwrap();
        assert_eq!(list[0].kind, ProposalKind::Add);
    }

    /// The interactive turn proposes deletions next to additions; the cron
    /// path (no buttons) strips them.
    #[test]
    fn deletions_ride_the_same_buttons_and_are_stripped_where_there_are_none() {
        let pipeline = body_of(include_str!("../bot/pipeline.rs"));
        let adds = pipeline.find(&format!("calendar::{}(&response.text", "extract_add_markers")).expect("adds");
        let dels = pipeline.find(&format!("calendar::{}(&add_cleaned)", "extract_del_markers")).expect("dels after adds");
        let reg = pipeline.find(&format!("calendar::{}(&target.handle.name, cal_dels", "register_deletions")).expect("resolved for this agent");
        let merged = pipeline.find(&format!("calendar_proposals.{}(del_proposals)", "extend")).expect("same buttons");
        assert!(adds < dels && dels < reg && reg < merged);
        assert!(!pipeline.contains(&format!("calendar::{}(", "confirm")), "the pipeline never writes");
        let reply = body_of(include_str!("../bot/agent_reply.rs"));
        assert!(reply.contains(&format!("calendar::{}(&text)", "extract_del_markers")), "no button elsewhere → stripped");
    }

    #[test]
    fn every_exit_of_a_reply_turn_posts_the_proposals() {
        let runner: String = body_of(include_str!("../bot/teloxide_runner.rs"))
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let start = runner.find("async fn dispatch_inbound_unit(").expect("turn handler");
        let f = &runner[start..];
        let f = &f[..f.find("\n}\n").expect("end of handler")];
        let taken = f.find("let (calendar_proposals, calendar_thread)").expect("proposals taken from the result");
        let tail = &f[taken..];
        let post = format!("{}(&bot, msg.chat.id.0, calendar_thread, &calendar_proposals)", "send_calendar_proposals");
        let mut from = 0;
        let mut exits = 0;
        for (at, _) in tail.match_indices("return Ok(());") {
            assert!(
                tail[from..at].contains(&post),
                "an early exit skips the calendar buttons:\n{}",
                &tail[from..at][tail[from..at].len().saturating_sub(600)..]
            );
            from = at;
            exits += 1;
        }
        assert!(exits >= 2, "expected the relay and streamed exits, found {exits}");
        assert!(tail[from..].contains(&post), "the fall-through tail posts them too");
    }


    fn ev_at(start: &str, end: &str, title: &str, id: &str) -> Event {
        let mut e = timed(start, end, title);
        e.id = Some(id.into());
        e
    }

    #[test]
    fn a_reminder_is_due_once_before_the_start_within_the_grace() {
        let n = now(); // 16:00 Taipei
        let demo_meeting = ev_at("2026-10-23T17:00:00+08:00", "2026-10-23T18:00:00+08:00", "會議", "a");
        let later = ev_at("2026-10-23T17:30:00+08:00", "2026-10-23T18:00:00+08:00", "晚一點", "b");
        let started = ev_at("2026-10-23T15:50:00+08:00", "2026-10-23T17:00:00+08:00", "已開始", "c");
        let stale = ev_at("2026-10-23T16:20:00+08:00", "2026-10-23T17:00:00+08:00", "錯過太久", "d");
        let mut whole_day = ev_at("2026-10-23", "2026-10-24", "全天", "e");
        whole_day.all_day = true;
        let all = [&demo_meeting, &later, &started, &stale, &whole_day];
        let hour = chrono::Duration::minutes(60);
        let none = std::collections::HashSet::new();
        let due: Vec<&str> = due_reminders(&all, hour, n, &none, &tz()).iter().map(|e| e.summary.as_str()).collect();
        assert_eq!(due, ["會議"], "exactly 60 min ahead; 'stale' passed 40 min ago (> 30 grace); started/all-day never");
        let done: std::collections::HashSet<String> = [reminder_key(&demo_meeting)].into_iter().collect();
        assert!(due_reminders(&all, hour, n, &done, &tz()).is_empty(), "never twice");
        // Moved on a phone → new key → reminded again at the new time.
        let moved = ev_at("2026-10-23T17:00:00+08:00", "2026-10-23T18:00:00+08:00", "會議", "a");
        let mut moved2 = moved.clone();
        moved2.start = "2026-10-23T17:10:00+08:00".into();
        assert_ne!(reminder_key(&moved), reminder_key(&moved2));
        // Next wake is the earliest future reminder moment.
        assert_eq!(next_reminder_at(&all, hour, n, &none, &tz()), Some(at("2026-10-23T08:30:00Z")));
    }

    #[test]
    fn the_reminder_says_how_long_is_actually_left() {
        let e = ev_at("2026-10-23T17:00:00+08:00", "2026-10-23T18:00:00+08:00", "會議", "a");
        assert_eq!(reminder_text(&e, at("2026-10-23T08:00:02Z"), &tz()), "⏰ 1 小時後：10/23（五）17:00–18:00 會議");
        assert_eq!(reminder_text(&e, at("2026-10-23T08:35:00Z"), &tz()), "⏰ 25 分鐘後：10/23（五）17:00–18:00 會議");
        assert_eq!(reminder_text(&e, at("2026-10-23T07:30:00Z"), &tz()), "⏰ 1 小時 30 分鐘後：10/23（五）17:00–18:00 會議");
    }

    #[test]
    fn the_digest_goes_out_once_after_its_time_and_only_with_events() {
        let t21 = chrono::NaiveTime::from_hms_opt(21, 0, 0).unwrap();
        let today = d("2026-10-23");
        assert!(!digest_due(at("2026-10-23T12:59:00Z"), t21, None, &tz()), "20:59 is early");
        assert!(digest_due(at("2026-10-23T13:00:00Z"), t21, None, &tz()));
        assert!(!digest_due(at("2026-10-23T13:30:00Z"), t21, Some(today), &tz()), "once a day");
        assert_eq!(next_digest_at(now(), t21, None, &tz()), at("2026-10-23T13:00:00Z"));
        assert_eq!(next_digest_at(now(), t21, Some(today), &tz()), at("2026-10-24T13:00:00Z"));

        let mut f = family();
        f.events.push(ev_at("2026-10-24T09:30:00+08:00", "2026-10-24T10:00:00+08:00", "游泳課", "s"));
        let mut trip = ev_at("2026-10-23", "2026-10-26", "範例展覽", "k");
        trip.all_day = true;
        f.events.push(trip);
        let t = taiwan();
        let text = digest_text(&[&f], &[&t], now(), &tz()).expect("tomorrow has events");
        assert_eq!(text, "🗓 明天 10/24（六）的行程：\n- 09:30–10:00 游泳課\n");
        // A day with only a day off is not worth a message.
        let quiet = digest_text(&[&family()], &[&t], at("2026-10-25T08:00:00Z"), &tz());
        assert_eq!(quiet, None, "10/26 has no events, only the day off");
        // The day off is mentioned when there are events too.
        let mut g = family();
        g.events.push(ev_at("2026-10-26T10:00:00+08:00", "2026-10-26T11:00:00+08:00", "爬山", "h"));
        let text = digest_text(&[&g], &[&t], at("2026-10-25T08:00:00Z"), &tz()).unwrap();
        assert!(text.ends_with("（明天放假：台灣光復節 補假）\n"), "{text}");
    }

    #[test]
    fn a_multi_day_event_shows_the_evening_before_it_starts_and_before_it_ends_only() {
        let mut f = family();
        f.events.push(ev_at("2026-12-20T15:00:00+08:00", "2026-12-22T12:00:00+08:00", "住宿｜範例旅館", "stay"));
        let t = taiwan();
        let eve = |day: &str| at(&format!("{day}T13:00:00Z"));
        let before_start = digest_text(&[&f], &[&t], eve("2026-12-19"), &tz()).expect("starts tomorrow");
        assert!(before_start.contains("- 15:00–12/22（二）12:00 住宿｜範例旅館"), "{before_start}");
        assert_eq!(digest_text(&[&f], &[&t], eve("2026-12-20"), &tz()), None, "the middle day is not repeated");
        let before_end = digest_text(&[&f], &[&t], eve("2026-12-21"), &tz()).expect("ends tomorrow");
        assert!(before_end.contains("- 12:00 結束：住宿｜範例旅館"), "{before_end}");
        assert_eq!(digest_text(&[&f], &[&t], eve("2026-12-22"), &tz()), None, "over");

        let mut g = family();
        let mut trip = ev_at("2026-12-29", "2027-01-01", "範例展覽", "k");
        trip.all_day = true;
        g.events.push(trip);
        assert!(digest_text(&[&g], &[&t], eve("2026-12-28"), &tz()).unwrap().contains("- 全天 範例展覽（12/29（二）～12/31（四））"));
        assert_eq!(digest_text(&[&g], &[&t], eve("2026-12-29"), &tz()), None);
        assert!(digest_text(&[&g], &[&t], eve("2026-12-30"), &tz()).unwrap().contains("- 全天 範例展覽（最後一天）"));
    }

    /// Call site: the digest builds its lines through [`digest_part`].
    #[test]
    fn the_digest_lists_events_through_digest_part() {
        let src = include_str!("mod.rs");
        let f = src.find("pub fn digest_text(").unwrap();
        let body = &src[f..f + src[f..].find("\n}\n").unwrap()];
        assert!(body.contains("digest_part(e, start, end, tz)"), "digest_text must use digest_part");
        assert!(!body.contains("time_part(e, tz)"), "no bypass around digest_part");
    }

    #[test]
    fn an_agents_own_reminder_for_the_same_event_and_time_covers_kages() {
        // 10:30 meeting, kage reminds at 09:30 (60 min before).
        let e = ev_at("2030-02-05T10:30:00+08:00", "2030-02-05T11:30:00+08:00", "會議", "demo-meeting");
        let other = ev_at("2030-02-05T15:00:00+08:00", "2030-02-05T16:00:00+08:00", "游泳", "swim");
        let hour = chrono::Duration::minutes(60);
        let events = vec![&e, &other];
        let say = |id: &str, t: &str| AgentReminder { event_id: id.into(), at: at(t) };
        // 08:30 (60 min before kage's) — the same notice.
        let c = covered_keys(&events, hour, &[say("demo-meeting", "2030-02-05T00:30:00Z")], &tz());
        assert!(c.contains(&reminder_key(&e)) && !c.contains(&reminder_key(&other)), "{c:?}");
        // Exactly 90 min apart still counts; 91 does not.
        assert_eq!(covered_keys(&events, hour, &[say("demo-meeting", "2030-02-05T00:00:00Z")], &tz()).len(), 1);
        assert!(covered_keys(&events, hour, &[say("demo-meeting", "2030-02-04T23:59:00Z")], &tz()).is_empty());
        // Same time, another event — not the same notice.
        assert!(covered_keys(&events, hour, &[say("swim", "2030-02-05T01:30:00Z")], &tz()).is_empty());
        // All-day events have no before-start reminder to cover.
        let mut allday = ev_at("2030-02-05", "2030-02-06", "範例日", "demo-day");
        allday.all_day = true;
        assert!(covered_keys(&[&allday], hour, &[say("demo-day", "2030-02-04T16:00:00Z")], &tz()).is_empty());
    }

    /// Call sites: the loop skips covered reminders (but records them), the
    /// /joblist view leaves them out, and the daemon registers the lister.
    #[test]
    fn covered_reminders_are_skipped_where_they_are_sent_and_listed() {
        let src = include_str!("mod.rs");
        let fnbody = |name: &str| {
            let f = src.find(name).unwrap();
            &src[f..f + src[f..].find("\n}\n").unwrap()]
        };
        let run = fnbody("pub async fn run_reminders(");
        assert!(run.contains("COVER_LISTER.get()") && run.contains("covered_keys("), "run_reminders asks who covers");
        let skip = run.find("if covered.contains(&reminder_key(e))").expect("covered ones are not posted");
        let push = run[skip..].find("st.reminded.push(").expect("but are recorded");
        assert!(run[skip..skip + push].contains("} else {\n                posts.push(reminder_text("), "{}", &run[skip..skip + push]);
        let planned = fnbody("pub fn planned_notices(");
        assert!(planned.contains("reminded.extend(covered_keys("), "/joblist must not promise a skipped one");
        let main = include_str!("../main.rs");
        assert!(main.contains(&format!("calendar::{}(", "set_cover_lister")) && main.contains(".agent_reminders()"));
        // Both /joblist views hand over the current list before asking.
        let runner = include_str!("../bot/teloxide_runner.rs");
        let note = format!("calendar::{}(crate::cron::scheduler::agent_reminders_in(", "note_agent_reminders");
        let ask = format!("calendar::{}(now, 7)", "planned_notices");
        let mut asks = 0;
        let mut from = 0;
        while let Some(i) = runner[from..].find(&ask) {
            let at = from + i;
            let window = &runner[at.saturating_sub(400)..at];
            assert!(window.contains(&note), "planned_notices without a fresh list: {}", &runner[at.saturating_sub(400)..at + 40]);
            asks += 1;
            from = at + ask.len();
        }
        assert_eq!(asks, 2, "both /joblist views");
    }

    #[test]
    fn reminder_state_forgets_a_day_after_the_start() {
        let mut st = RemindState {
            reminded: vec![
                ("old|x".into(), at("2026-10-21T08:00:00Z")),
                ("new|y".into(), at("2026-10-23T09:00:00Z")),
            ],
            digest_last: Some(d("2026-10-22")),
        };
        st.prune(now());
        assert_eq!(st.reminded.len(), 1);
        let raw = serde_json::to_string(&st).unwrap();
        assert_eq!(serde_json::from_str::<RemindState>(&raw).unwrap(), st);
        assert_eq!(serde_json::from_str::<RemindState>("{}").unwrap(), RemindState::default(), "a fresh file is fine");
    }

    /// Call sites: the loop posts what is due and sleeps until the next
    /// moment; the daemon wires the poster to the scheduler.
    #[test]
    fn the_loop_posts_due_reminders_and_wakes_for_the_next() {
        let body = body_of(include_str!("mod.rs"));
        let init = &body[body.find("pub fn init(").expect("init exists")..];
        let init = &init[..init.find("\npub fn ").unwrap_or(init.len())];
        let fresh = init.find(&format!("{}(Utc::now())", "ensure_fresh")).unwrap();
        let post = init.find(&format!("{}(Utc::now())", "run_reminders")).expect("the loop posts reminders");
        assert!(fresh < post, "from a freshly refreshed copy");
        assert!(init.contains(&format!("{}(rt, now)", "next_wake")), "and wakes for the next one");
        let main = body_of(include_str!("../main.rs"));
        assert!(
            main.contains(&format!("calendar::{}(", "set_notify_runner")) && main.contains(".post_notice("),
            "the daemon gives the calendar a way to post"
        );
        let sched = body_of(include_str!("../cron/scheduler.rs"));
        let pn = &sched[sched.find("pub async fn post_notice_checked").expect("scheduler can post")..];
        assert!(pn[..pn.find("\n    }\n").unwrap()].contains("self.send_to_thread_with_overflow("));
        let plain = &sched[sched.find("pub async fn post_notice(").unwrap()..];
        assert!(plain[..plain.find("\n    }\n").unwrap()].contains("self.post_notice_checked("));
    }


    fn by(mut e: Event, creator: &str, id: &str) -> Event {
        e.creator = Some(creator.into());
        e.id = Some(id.into());
        e
    }

    #[test]
    fn only_new_content_not_made_by_kage_is_collected() {
        let old = family().events;
        let mut new: Vec<Event> = old.iter().cloned().map(|e| by(e, "member@example.invalid", "x")).collect();
        assert!(
            collect_changes(&old, &new, Some("kage@sa.iam")).is_empty(),
            "a copy without ids/creators compared with one that has them is not a change"
        );
        new.push(by(timed("2026-10-28T09:00:00+08:00", "2026-10-28T10:00:00+08:00", "家人加的"), "member@example.invalid", "a"));
        new.push(by(timed("2026-10-29T09:00:00+08:00", "2026-10-29T10:00:00+08:00", "kage 寫的"), "kage@sa.iam", "b"));
        let got: Vec<String> = collect_changes(&old, &new, Some("kage@sa.iam")).into_iter().map(|e| e.summary).collect();
        assert_eq!(got, ["家人加的"], "kage's own writes were confirmed before they were made");
        // Unknown kage e-mail (key not loaded yet): check everything new.
        assert_eq!(collect_changes(&old, &new, None).len(), 2);
    }

    #[test]
    fn changes_wait_five_quiet_minutes() {
        let t = now();
        assert!(!settled(t, t + chrono::Duration::minutes(4)));
        assert!(settled(t, t + CHECK_SETTLE));
        // …and the hand-over actually asks (call site, not just the helper).
        let body = body_of(include_str!("mod.rs"));
        let take = &body[body.find("pub fn take_settled(").expect("exists")..];
        let take = &take[..take.find("\npub fn ").unwrap_or(take.len())];
        assert!(
            take.contains(&format!("is_some_and(|t| {}(t, now))", "settled")),
            "take_settled must wait for the changes to settle"
        );
    }

    #[test]
    fn kage_checks_the_date_arithmetic_itself() {
        let (f, t) = (family(), taiwan());
        let others: Vec<&Event> = f.events.iter().collect();
        let days_off: Vec<&Event> = t.events.iter().filter(|e| e.day_off).collect();
        // Clean: nothing to say.
        let clean = timed("2026-10-28T09:00:00+08:00", "2026-10-28T10:00:00+08:00", "家人加的");
        assert!(rule_findings(&clean, &others, &days_off, now(), &tz()).is_empty());
        // Overlaps the demo_meeting.
        let clash = timed("2026-10-27T10:30:00+08:00", "2026-10-27T11:30:00+08:00", "家長會");
        let f1 = rule_findings(&clash, &others, &days_off, now(), &tz());
        assert_eq!(f1, ["和「會議」時間重疊（10/27（二）10:00–11:00 會議）"]);
        // On the 10/26 day off.
        let holiday_visit = timed("2026-10-26T09:00:00+08:00", "2026-10-26T10:00:00+08:00", "去圖書館");
        let f2 = rule_findings(&holiday_visit, &others, &days_off, now(), &tz());
        assert_eq!(f2, ["落在國定假日：10/26（一）台灣光復節 補假（放假）"]);
        // 00:00, over 12 hours, in the past.
        let odd = timed("2026-10-20T00:00:00+08:00", "2026-10-20T13:00:00+08:00", "怪");
        let f3 = rule_findings(&odd, &others, &days_off, now(), &tz());
        assert!(f3.contains(&"時間是 00:00，可能沒設時間".to_string()), "{f3:?}");
        assert!(f3.contains(&"超過 12 小時".to_string()), "{f3:?}");
        assert!(f3.contains(&"時間已經過了（可能打錯日期）".to_string()), "{f3:?}");
        // Across midnight.
        let late = timed("2026-10-28T22:00:00+08:00", "2026-10-29T01:00:00+08:00", "夜車");
        assert_eq!(rule_findings(&late, &others, &days_off, now(), &tz()), ["跨過午夜"]);
        // Ending exactly at midnight is not "across".
        let to_midnight = timed("2026-10-28T22:00:00+08:00", "2026-10-29T00:00:00+08:00", "晚場");
        assert!(rule_findings(&to_midnight, &others, &days_off, now(), &tz()).is_empty());
        // A second copy with the same title and time is named a duplicate.
        let mut dup = f.events[2].clone();
        dup.id = Some("other".into());
        let f4 = rule_findings(&dup, &others, &days_off, now(), &tz());
        assert!(f4.contains(&"和另一筆同名同時間的行程重複".to_string()), "{f4:?}");
    }

    #[test]
    fn the_check_prompt_carries_the_change_the_clues_and_the_contract() {
        let item = ChangedItem {
            calendar: "家族".into(),
            event: timed("2026-10-31T09:30:00+08:00", "2026-10-31T10:00:00+08:00", "小綠隊例會"),
            findings: vec!["和「X」時間重疊".into()],
        };
        let batch = ChangeBatch {
            check: crate::config::schema::CalendarCheckSpec {
                agent: "總管".into(),
                post_to: "Jobs".into(),
                dispatcher: None,
                model: None,
                effort: 2,
            },
            items: vec![item],
        };
        let p = build_check_prompt(&batch, "\n\n== 行事曆 ==\n", "【現在時間】x\n", &tz());
        for needle in [
            "【現在時間】x",
            "== 行事曆 ==",
            "- 10/31（六）09:30–10:00 小綠隊例會（家族）",
            "  · 程式檢查：和「X」時間重疊",
            "整個回覆只寫「無異常」三個字",
            "不要寫只有 owner 能看的記憶內容",
            "不要評論這個行程該不該排",
        ] {
            assert!(p.contains(needle), "missing {needle:?}:\n{p}");
        }
    }

    #[test]
    fn all_clear_is_silent_and_anything_else_is_posted() {
        for quiet in ["無異常", "無異常。", "  無異常\n", ""] {
            assert!(is_all_clear(quiet), "{quiet:?}");
        }
        for loud in ["無異常，但 10/31 那天…", "10/31 可能撞到"] {
            assert!(!is_all_clear(loud), "{loud:?}");
        }
        assert_eq!(format_check_notice(" 10/31 可能撞到 \n"), "📅 日曆剛有變動，可能要注意：\n10/31 可能撞到");
    }

    /// The runner must stay silent on all-clear and post to `post_to`, with
    /// the configured model — asserted where it happens (the scheduler).
    #[test]
    fn the_scheduler_runs_the_check_with_its_model_and_stays_quiet_when_clear() {
        let sched = body_of(include_str!("../cron/scheduler.rs"));
        let start = sched.find("pub async fn run_calendar_check").expect("runner exists");
        let body = &sched[start..];
        let body = &body[..body[1..].find("\n    pub async fn ").map(|i| i + 1).unwrap_or(body.len())];
        let resolve = body.find(&format!("{}(", "resolve_job_dispatcher")).expect("model override honoured");
        let dispatch = body.find(&format!(".{}(", "dispatch_ephemeral")).expect("a one-off turn");
        let quiet = body.find(&format!("calendar::{}(", "is_all_clear")).expect("silence on all-clear");
        let post = body.find(&format!("{}(post", "self.send_to_thread")).expect("posted to post_to");
        assert!(resolve < dispatch && dispatch < quiet && quiet < post, "resolve → dispatch → quiet check → post");
        let main = body_of(include_str!("../main.rs"));
        assert!(
            main.contains(&format!("calendar::{}(", "set_check_runner")) && main.contains(".run_calendar_check(batch)"),
            "the daemon hands settled batches to the scheduler"
        );
    }

    #[test]
    fn cache_round_trips_and_a_bad_file_reads_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = cache_path(dir.path(), "家族/測試");
        assert!(path.ends_with("calendar/家族_測試.json"), "{}", path.display());
        let c = family();
        write_cache(&path, &c).unwrap();
        assert_eq!(read_cache(&path), Some(c));
        std::fs::write(&path, "{broken").unwrap();
        assert_eq!(read_cache(&path), None);
        // A copy written before the day-off / window fields existed still loads.
        std::fs::write(&path, r#"{"name":"家族","id":"x","synced_at":null,"events":[{"start":"2026-10-25","end":"2026-10-26","all_day":true,"summary":"a","location":null}],"last_error":null,"last_error_at":null}"#).unwrap();
        let old = read_cache(&path).expect("older copies stay readable");
        assert!(!old.events[0].day_off && old.window_from.is_none());
    }

    fn body_of(src: &'static str) -> &'static str {
        &src[..src.find("#[cfg(test)]").unwrap_or(src.len())]
    }

    #[test]
    fn the_interactive_turn_refreshes_injects_records_and_resolves_queries() {
        let body = body_of(include_str!("../bot/pipeline.rs"));
        let fresh = body.find(&format!("calendar::{}(", "ensure_fresh")).expect("refresh before the turn");
        let block = body
            .find(&format!("calendar::{}(&target.handle.name", "turn_block"))
            .expect("block built for this agent by name");
        assert!(fresh < block, "refresh must come before the block is built");
        assert!(
            body.contains(&format!("{{{}}}{{rolling_summary_hint}}", "calendar_hint")),
            "the block must reach the prompt"
        );
        assert!(body.contains(&format!("calendar::{}(&target.handle.name", "mark_seen")), "record what was shown");
        let parse = body
            .find(&format!("calendar::{}(&response.text)", "extract_cal_markers"))
            .expect("queries must be read from the reply");
        let answer = body.find(&format!("calendar::{}(", "answer_queries")).expect("and answered");
        let resume = body.find(&format!("calendar::{}(", "build_query_followup")).expect("and fed back");
        assert!(parse < answer && answer < resume, "parse → answer → resume");
    }

    #[test]
    fn cron_turns_carry_the_full_calendar_and_strip_queries() {
        let sched = body_of(include_str!("../cron/scheduler.rs"));
        let fresh = sched.find(&format!("calendar::{}(", "ensure_fresh")).expect("cron refreshes too");
        let block = sched.find(&format!("calendar::{}(&agent.handle.name", "cron_block")).expect("cron injects");
        assert!(fresh < block);
        assert!(sched.contains("{calendar}"), "the block must reach the cron prompt");
        let reply = body_of(include_str!("../bot/agent_reply.rs"));
        assert!(
            reply.contains(&format!("calendar::{}(", "extract_cal_markers")),
            "a query in a turn with no second round must not reach the chat as syntax"
        );
    }

    #[test]
    fn a_change_is_described_and_no_change_is_silent() {
        let old = family().events;
        assert_eq!(describe_change(&old, &old), None);
        let mut added = old.clone();
        added.push(timed("2026-10-28T09:00:00+08:00", "2026-10-28T10:00:00+08:00", "手機上新增"));
        assert_eq!(describe_change(&old, &added).as_deref(), Some("4 → 5 筆（新增 1、移除 0）"));
        let mut moved = old.clone();
        moved[1].start = "2026-10-26T09:30:00+08:00".into();
        assert_eq!(describe_change(&old, &moved).as_deref(), Some("4 → 4 筆（新增 1、移除 1）"));
    }

    #[test]
    fn kage_keeps_refreshing_in_the_background() {
        let body = body_of(include_str!("mod.rs"));
        let init = &body[body.find("pub fn init(").expect("init exists")..];
        let init = &init[..init.find("\npub fn ").unwrap_or(init.len())];
        assert!(init.contains(&format!("{}(Utc::now())", "ensure_fresh")), "the loop refreshes");
        assert!(
            init.contains(&format!("{{ CHECK_POLL }} else {{ {} }}", "BACKGROUND_EVERY")),
            "and waits the background cadence between passes (a minute while changes settle)"
        );
        assert!(init.contains("tokio::time::sleep(wait)"), "the wait is actually slept");
        assert!(init.contains("loop {"), "repeatedly, not once");
        let take = init.find(&format!("{}(Utc::now())", "take_settled")).expect("settled changes are taken");
        let run = init.find(&format!("{}.get()", "CHECK_RUNNER")).expect("and handed to the runner");
        assert!(take < run);
        assert!(BACKGROUND_EVERY <= Duration::from_secs(15 * 60), "a same-day reminder cannot wait an hour");
    }

    #[test]
    fn every_agent_is_taught_the_rules_and_kage_starts_the_calendar() {
        let grounding = body_of(include_str!("../bot/startup_context.rs"));
        assert!(
            grounding.contains(&format!("calendar::{}(agent_name)", "capability_instructions")),
            "the rules ride in the shared grounding"
        );
        let main = body_of(include_str!("../main.rs"));
        let init_call = main.find(&format!("calendar::{}(", "init")).expect("the daemon sets it up");
        let args = &main[init_call..init_call + main[init_call..].find(");").unwrap()];
        for needle in ["&data_dir", "cfg.calendars.clone()", "cfg.calendar_check.clone()", "cfg.calendar_reminders.clone()"] {
            assert!(args.contains(needle), "init must be given {needle}");
        }
    }


    #[test]
    fn a_single_event_from_google_parses_like_the_list_and_cancelled_is_gone() {
        let body = r#"{"id":"ga","status":"confirmed","summary":" 會議 ","location":"光點路","start":{"dateTime":"2026-10-27T10:00:00+08:00"},"end":{"dateTime":"2026-10-27T11:00:00+08:00"},"creator":{"email":"x@y"}}"#;
        let e = parse_single_event(body).unwrap().expect("a live event");
        let listed = parse_events(&format!(r#"{{"items":[{body}]}}"#), false).unwrap().0;
        assert_eq!(e, listed[0], "the same normalisation as events.list");
        let gone = r#"{"id":"ga","status":"cancelled"}"#;
        assert_eq!(parse_single_event(gone).unwrap(), None);
        assert!(parse_single_event("{broken").is_err());
    }

    #[test]
    fn freshness_compares_what_a_person_sees() {
        let orig = with_id(timed("2026-10-27T10:00:00+08:00", "2026-10-27T11:00:00+08:00", "會議"), "ga");
        let mut same = orig.clone();
        same.creator = Some("someone@else".into());
        assert_eq!(freshness(&orig, Some(&same)), Freshness::Same, "ids and creators do not count");
        let mut moved = orig.clone();
        moved.start = "2026-10-27T10:30:00+08:00".into();
        assert_eq!(freshness(&orig, Some(&moved)), Freshness::Changed(moved.clone()));
        let mut renamed = orig.clone();
        renamed.summary = "會議（改約）".into();
        assert!(matches!(freshness(&orig, Some(&renamed)), Freshness::Changed(_)));
        assert_eq!(freshness(&orig, None), Freshness::Gone);
    }

    #[test]
    fn a_stale_proposal_is_closed_and_says_propose_again() {
        let before = with_id(timed("2026-10-27T10:00:00+08:00", "2026-10-27T11:00:00+08:00", "會議"), "ga");
        let mut p = Proposal {
            id: "9e1".into(),
            kind: ProposalKind::Edit,
            calendar: "家族".into(),
            event: before.clone(),
            before: Some(before.clone()),
            proposed_by: "健康".into(),
            created_at: now(),
            status: ProposalStatus::Pending,
        };
        assert_eq!(advance(&mut p, ProposalStatus::Stale), Err("這筆還沒確認"), "only after a press");
        assert!(advance(&mut p, ProposalStatus::Editing).is_ok());
        assert!(advance(&mut p, ProposalStatus::Stale).is_ok());
        assert_eq!(advance(&mut p, ProposalStatus::Editing), Err(STALE_NOTICE), "never written after");
        let raw = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<Proposal>(&raw).unwrap(), p, "kept on disk across restarts");
        let mut d = p.clone();
        d.kind = ProposalKind::Delete;
        d.status = ProposalStatus::Pending;
        assert!(advance(&mut d, ProposalStatus::Deleting).is_ok());
        assert!(advance(&mut d, ProposalStatus::Stale).is_ok());

        let mut moved = before.clone();
        moved.start = "2026-10-27T14:00:00+08:00".into();
        moved.end = "2026-10-27T15:00:00+08:00".into();
        let t = stale_text(&p, &Freshness::Changed(moved), &tz());
        assert!(t.contains(STALE_NOTICE), "{t}");
        assert!(t.contains("原本：10/27（二）10:00–11:00 會議"), "{t}");
        assert!(t.contains("現在：10/27（二）14:00–15:00 會議"), "{t}");
        let g = stale_text(&p, &Freshness::Gone, &tz());
        assert!(g.contains("已經不在日曆上"), "{g}");
    }

    /// Call-site guard: the fresh read sits between the press and the write,
    /// in both paths. Needles assembled at runtime.
    #[test]
    fn edit_and_delete_read_google_before_they_write() {
        let body = body_of(include_str!("mod.rs"));
        for (func, write) in [("confirm_edit", "patch_event"), ("confirm_delete", "delete_event")] {
            let start = body.find(&format!("async fn {func}(")).expect(func);
            let f = &body[start..];
            let f = &f[..f[1..].find("\n}\n").map(|i| i + 1).unwrap_or(f.len())];
            let read = f.find(&format!("{}(&token", "fetch_event")).unwrap_or_else(|| panic!("{func} reads first"));
            let judge = f.find(&format!("{}(&", "freshness")).unwrap_or_else(|| panic!("{func} compares"));
            let wrote = f.find(&format!("{write}(&token")).unwrap_or_else(|| panic!("{func} writes"));
            assert!(read < judge && judge < wrote, "{func}: read → compare → write");
            assert!(f.contains(&format!("ProposalStatus::{}", "Stale")), "{func} closes a stale proposal");
        }
        let edit = &body[body.find("async fn confirm_edit(").unwrap()..];
        assert!(edit.contains("p.before.as_ref()") || edit.contains("&before"), "edit compares against 原本");
    }

    #[test]
    fn rules_say_a_photographed_dated_slip_gets_proposed() {
        let full = capability_text(&["家族".to_string()], None);
        assert!(full.contains("拍到有日期的單子"), "{full}");
        assert!(full.contains("回診單") && full.contains("通知單"), "{full}");
        assert!(full.contains("前置提醒"), "{full}");
    }



    fn all_day(date: &str, next: &str, title: &str) -> Event {
        Event {
            start: date.into(),
            end: next.into(),
            all_day: true,
            summary: title.into(),
            location: None,
            day_off: false,
            id: None,
            creator: None,
        }
    }

    fn island_hotel() -> Event {
        let mut e = timed(
            "2026-12-15T15:00:00+08:00",
            "2026-12-16T11:00:00+08:00",
            "住宿｜小島北區館（入住15:00／退房11:00・預約號 dEmO0001bOoK0002）",
        );
        e.location = Some("小島大飯店北區館 範例園區展示館".into());
        e.id = Some("island_hotel-id".into());
        e
    }

    fn blue_hotel() -> Event {
        timed("2026-12-16T15:00:00+08:00", "2026-12-18T11:00:00+08:00", "住宿｜藍天會館（入住15:00／退房11:00・2晚含早）")
    }

    #[test]
    fn a_proposal_for_an_event_already_on_the_calendar_is_a_duplicate() {
        let existing = vec![island_hotel(), blue_hotel()];
        // The booking mail's date as an all-day idea.
        let mail_idea = all_day("2026-12-16", "2026-12-17", "【小島大飯店北區館】訂房確認通知");
        let dup = duplicate_of(&mail_idea, &existing, &tz()).expect("小島 is already there");
        assert_eq!(dup.id.as_deref(), Some("island_hotel-id"), "{dup:?}");
        // The other hotel that day is matched by its own name, not by 「訂房」.
        let other = all_day("2026-12-16", "2026-12-17", "藍天會館大飯店 訂房確認");
        let dup = duplicate_of(&other, &existing, &tz()).expect("藍天 is already there");
        assert!(dup.summary.contains("藍天"), "{dup:?}");
        // A booking code is a whole word, whatever its case.
        let code = timed("2026-12-16T09:00:00+08:00", "2026-12-16T10:00:00+08:00", "Booking DEMO0001BOOK0002 reminder");
        assert!(duplicate_of(&code, &existing, &tz()).is_some());
        // A one-word title needs only that word.
        let demo_meeting = vec![timed("2030-02-03T10:30:00+08:00", "2030-02-03T11:30:00+08:00", "會議")];
        let again = all_day("2030-02-03", "2030-02-04", "會議報到提醒");
        assert!(duplicate_of(&again, &demo_meeting, &tz()).is_some());
        // …and a Latin word that is all a title says (after 報名／確認) likewise.
        let conf = vec![timed("2030-03-01T08:30:00+08:00", "2030-03-01T17:30:00+08:00", "DEMOEXPO 2030（上午展示）")];
        let signup = all_day("2030-03-01", "2030-03-02", "DEMOEXPO 2030 報名確認");
        assert!(duplicate_of(&signup, &conf, &tz()).is_some());
    }

    #[test]
    fn same_name_another_time_or_same_time_another_thing_is_not_a_duplicate() {
        let existing = vec![island_hotel()];
        // Same hotel, a later stay: the times do not meet.
        let later = all_day("2027-01-08", "2027-01-09", "小島大飯店北區館 訂房確認");
        assert_eq!(duplicate_of(&later, &existing, &tz()), None);
        // Starts exactly when the stay ends: back to back, not overlapping.
        let after = timed("2026-12-16T11:00:00+08:00", "2026-12-16T12:00:00+08:00", "小島北區館 早午餐");
        assert_eq!(duplicate_of(&after, &existing, &tz()), None);
        // Same day, nothing in common.
        let water = all_day("2026-12-16", "2026-12-17", "南區停水通知");
        assert_eq!(duplicate_of(&water, &existing, &tz()), None);
        // Only generic words in common (訂房／確認／入住／住宿…) say nothing.
        let generic = all_day("2026-12-16", "2026-12-17", "訂房確認：入住提醒");
        assert_eq!(duplicate_of(&generic, &existing, &tz()), None);
        // One shared place name is not enough when both titles say more.
        let tax = all_day("2026-12-16", "2026-12-17", "北區縣稅務局 繳費通知");
        assert_eq!(duplicate_of(&tax, &existing, &tz()), None);
        // …not even a three-character one, whose two overlapping pieces
        // (台北＋北市) are still one name .
        let demo_meeting = vec![all_day("2026-12-24", "2026-12-25", "台北市會議報到")];
        let taipei_tax = all_day("2026-12-24", "2026-12-25", "台北市稅務局 繳費通知");
        assert_eq!(duplicate_of(&taipei_tax, &demo_meeting, &tz()), None);
        // A shared platform word is one thing in common, not a match (round 2).
        let english = vec![timed("2026-12-16T09:00:00+08:00", "2026-12-16T10:00:00+08:00", "Zoom 英文課")];
        let talk = all_day("2026-12-16", "2026-12-17", "Zoom 理財講座");
        assert_eq!(duplicate_of(&talk, &english, &tz()), None);
        // Bare numbers (years, times, amounts) are not names.
        let year = all_day("2026-12-16", "2026-12-17", "2026 年度展覽 11:00");
        assert_eq!(duplicate_of(&year, &existing, &tz()), None);
        let party = vec![timed("2026-12-16T18:00:00+08:00", "2026-12-16T21:00:00+08:00", "2026 尾牙")];
        let exhibit = all_day("2026-12-16", "2026-12-17", "2026 年度展覽");
        assert_eq!(duplicate_of(&exhibit, &party, &tz()), None, "a shared year is not a shared name");
    }

    /// Call-site guard (assert at the CALLER): every add proposal — the agents'
    /// [KAGE_CAL_ADD] and the mail digest's ideas alike — goes through
    /// `register_proposals`, which must check kage's copy and refuse a repeat
    /// before keeping it. Needles assembled at runtime.
    #[test]
    fn register_proposals_refuses_what_is_already_on_the_calendar() {
        let src = body_of(include_str!("mod.rs"));
        let head = ["pub fn ", "register_proposals("].concat();
        let start = src.find(&head).expect("register_proposals exists");
        let rest = &src[start + head.len()..];
        let body = &rest[..rest.find("\npub fn ").unwrap_or(rest.len())];
        let copy = body.find(&["rt.", "caches.read("].concat()).expect("reads kage's copy of the calendars");
        let check = body
            .find(&["duplicate_of(&add.event, ", "&existing, &tz)"].concat())
            .expect("each add is checked against the copy");
        let keep = body.find(&["list.", "push(p"].concat()).expect("a proposal is kept");
        assert!(copy < check && check < keep, "copy → check → keep");
        let refused = &body[check..keep];
        assert!(refused.contains(&["rejects.", "push("].concat()), "a repeat is reported, not just computed");
        assert!(refused.contains(&["continue", ";"].concat()), "and not kept");
    }
}
