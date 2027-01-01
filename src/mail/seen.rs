
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{Duration, NaiveDate};
use serde::{Deserialize, Serialize};

use super::MailItem;

/// A kind seen on this many different days in the last [`WINDOW_DAYS`] is routine.
pub const ROUTINE_DAYS: usize = 2;
/// How far back「最近一週」looks (yesterday and the six days before it).
pub const WINDOW_DAYS: i64 = 7;
/// Dates older than this are forgotten.
pub const KEEP_DAYS: i64 = 14;

/// Words that mean something went wrong — such a mail is always listed, even
/// when the kind is routine. Not 「異常」: it sits in ordinary mail footers.
const FAILED_WORDS: &[&str] = &[
    "失敗", "未成功", "不成功", "餘額不足", "failed", "failure", "declined", "unsuccessful", "insufficient",
];

/// kind hash → the Taipei dates (YYYY-MM-DD) it was in a digest's picks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Seen(pub BTreeMap<String, Vec<String>>);

/// The sender's address, lower-cased: inside `<…>` when there is one, else
/// the whole header.
fn sender_address(from: &str) -> String {
    let addr = match (from.rfind('<'), from.rfind('>')) {
        (Some(a), Some(b)) if a < b => &from[a + 1..b],
        _ => from,
    };
    addr.trim().to_lowercase()
}

/// Sender address + the subject's letters only (any script; digits — full
/// width too — punctuation, symbols and spaces dropped, lower-cased).
pub fn kind_key(m: &MailItem) -> String {
    let letters: String = m.subject.chars().filter(|c| c.is_alphabetic()).flat_map(char::to_lowercase).collect();
    format!("{}\n{}", sender_address(&m.from), letters)
}

/// FNV-1a, 64 bit. Stable across Rust versions and machines.
pub fn fnv1a64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// What is stored on disk for a kind: the key's hash, 16 hex digits.
pub fn kind_id(m: &MailItem) -> String {
    format!("{:016x}", fnv1a64(&kind_key(m)))
}

/// Subject or Gmail's opening says something failed.
pub fn looks_failed(m: &MailItem) -> bool {
    let hay = format!("{}\n{}", m.subject, m.snippet).to_lowercase();
    FAILED_WORDS.iter().any(|w| hay.contains(w))
}

impl Seen {
    /// Different days this kind was seen before today, within the last
    /// [`WINDOW_DAYS`] (several mails on one day count once).
    pub fn days_before(&self, id: &str, today: NaiveDate) -> usize {
        let Some(dates) = self.0.get(id) else { return 0 };
        let from = today - Duration::days(WINDOW_DAYS);
        let mut days: Vec<NaiveDate> = dates
            .iter()
            .filter_map(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
            .filter(|d| *d >= from && *d < today)
            .collect();
        days.sort();
        days.dedup();
        days.len()
    }

    /// Note that this kind was in today's picks.
    pub fn mark(&mut self, id: &str, today: NaiveDate) {
        let d = today.format("%Y-%m-%d").to_string();
        let dates = self.0.entry(id.to_string()).or_default();
        if !dates.contains(&d) {
            dates.push(d);
            dates.sort();
        }
    }

    /// Forget dates older than [`KEEP_DAYS`] (and unreadable ones), and kinds
    /// left with none.
    pub fn prune(&mut self, today: NaiveDate) {
        let keep_from = today - Duration::days(KEEP_DAYS);
        for dates in self.0.values_mut() {
            dates.retain(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok_and(|d| d >= keep_from));
        }
        self.0.retain(|_, dates| !dates.is_empty());
    }
}

/// Routine = not a security alert, nothing failed, and the kind was already
/// in [`ROUTINE_DAYS`] different days' digests this past week.
pub fn is_routine(m: &MailItem, cat: super::Category, seen: &Seen, today: NaiveDate) -> bool {
    cat != super::Category::Security && !looks_failed(m) && seen.days_before(&kind_id(m), today) >= ROUTINE_DAYS
}

/// Where [`Seen`] lives.
pub fn seen_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mail").join("seen.json")
}

/// Missing or unreadable → empty (the worst case is listing a routine mail again).
pub fn read_seen(path: &Path) -> Seen {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Written through a temp file and a rename, so a crash leaves the old one.
pub fn write_seen(path: &Path, s: &Seen) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string(s).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::Category;

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }
    fn m(from: &str, subject: &str, snippet: &str) -> MailItem {
        MailItem {
            id: "x".into(),
            from: from.into(),
            subject: subject.into(),
            snippet: snippet.into(),
            received_ms: 1,
            labels: vec!["INBOX".into()],
        }
    }
    const PAYMENT: &str = "examplepay <service@examplepay.invalid>";

    #[test]
    fn fnv1a64_matches_the_published_vectors() {
        assert_eq!(fnv1a64(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64("a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64("foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn only_numbers_dates_and_amounts_differ_means_same_kind() {
        let a = m(PAYMENT, "【examplepay】定期定額 2026/10/31 扣款 NT$1,000 通知", "");
        let b = m(PAYMENT, "【examplepay】定期定額 2026/11/01 扣款 NT$2,500 通知", "");
        assert_eq!(kind_key(&a), kind_key(&b));
        assert_eq!(kind_id(&a), kind_id(&b));
        // Full-width digits are numbers too.
        let c = m(PAYMENT, "【examplepay】定期定額 ２０２６／１１／０２ 扣款 NT$１,０００ 通知", "");
        assert_eq!(kind_id(&a), kind_id(&c));
        // Same address written differently (display name, case) — same sender.
        let d = m("\"示範支付\" <Service@examplepay.invalid>", "【examplepay】定期定額 2026/11/03 扣款 NT$1,000 通知", "");
        assert_eq!(kind_id(&a), kind_id(&d));
    }

    #[test]
    fn the_sender_is_the_address_inside_the_brackets() {
        assert_eq!(sender_address("examplepay <Service@examplepay.invalid>"), "service@examplepay.invalid");
        assert_eq!(sender_address("X<a@b.example>"), "a@b.example", "no space before the bracket");
        assert_eq!(sender_address(" A@B.example "), "a@b.example", "a bare address is the whole header");
        assert_eq!(sender_address("broken <a@b.example"), "broken <a@b.example", "no closing bracket → whole header");
    }

    #[test]
    fn different_words_or_sender_is_a_different_kind() {
        let a = m(PAYMENT, "定期定額扣款通知", "");
        assert_ne!(kind_id(&a), kind_id(&m(PAYMENT, "定期定額扣款失敗通知", "")));
        assert_ne!(kind_id(&a), kind_id(&m("Other <x@other.example>", "定期定額扣款通知", "")));
        // A bare address is the sender too.
        assert_ne!(kind_id(&m("a@x.invalid", "通知", "")), kind_id(&m("b@x.invalid", "通知", "")));
        assert_eq!(kind_id(&m("a@x.invalid", "通知", "")).len(), 16);
    }

    #[test]
    fn two_different_days_in_the_last_week_is_routine() {
        let today = day(2026, 11, 3);
        let mail = m(PAYMENT, "定期定額扣款通知", "");
        let id = kind_id(&mail);
        let mut s = Seen::default();
        s.mark(&id, day(2026, 11, 1));
        assert!(!is_routine(&mail, Category::Bill, &s, today), "one day is not a habit");
        s.mark(&id, day(2026, 11, 2));
        assert_eq!(s.days_before(&id, today), 2);
        assert!(is_routine(&mail, Category::Bill, &s, today));
    }

    #[test]
    fn two_days_but_one_outside_the_week_is_not_routine() {
        let today = day(2026, 11, 9);
        let mail = m(PAYMENT, "定期定額扣款通知", "");
        let id = kind_id(&mail);
        let mut s = Seen::default();
        s.mark(&id, day(2026, 11, 1)); // 8 days ago
        s.mark(&id, day(2026, 11, 8));
        assert_eq!(s.days_before(&id, today), 1);
        assert!(!is_routine(&mail, Category::Bill, &s, today));
        // Seven days ago is still inside.
        s.mark(&id, day(2026, 11, 2));
        assert!(is_routine(&mail, Category::Bill, &s, today));
    }

    #[test]
    fn several_mails_on_one_day_count_once_and_today_does_not_count() {
        let today = day(2026, 11, 3);
        let id = "k";
        let mut s = Seen::default();
        s.mark(id, day(2026, 11, 2));
        s.mark(id, day(2026, 11, 2));
        s.mark(id, today);
        assert_eq!(s.0[id].len(), 2, "marking the same day twice stores it once");
        assert_eq!(s.days_before(id, today), 1, "today is not 'before today'");
        let dup = Seen(BTreeMap::from([(id.to_string(), vec!["2026-11-02".into(), "2026-11-02".into()])]));
        assert_eq!(dup.days_before(id, today), 1, "a duplicated date on disk still counts once");
    }

    #[test]
    fn security_and_failures_are_never_routine() {
        let today = day(2026, 11, 3);
        let mut s = Seen::default();
        let sec = m("Google <no-reply@accounts.google.com>", "安全性快訊", "新裝置登入");
        let failed = m(PAYMENT, "定期定額扣款通知", "本期扣款失敗，請確認餘額");
        let failed_en = m(PAYMENT, "定期定額扣款通知", "Your payment was declined");
        for x in [&sec, &failed, &failed_en] {
            s.mark(&kind_id(x), day(2026, 11, 1));
            s.mark(&kind_id(x), day(2026, 11, 2));
        }
        assert!(!is_routine(&sec, Category::Security, &s, today));
        assert!(!is_routine(&failed, Category::Bill, &s, today));
        assert!(!is_routine(&failed_en, Category::Bill, &s, today));
        assert!(looks_failed(&m(PAYMENT, "餘額不足提醒", "")));
        assert!(looks_failed(&m(PAYMENT, "扣款未成功", "")));
        assert!(!looks_failed(&m(PAYMENT, "扣款通知", "如有異常請聯繫客服")), "「異常」 is a footer word");
    }

    #[test]
    fn prune_forgets_dates_older_than_two_weeks() {
        let today = day(2026, 11, 20);
        let mut s = Seen(BTreeMap::from([
            ("old".to_string(), vec!["2026-11-01".into(), "2026-11-05".into()]),
            ("mixed".to_string(), vec!["2026-11-05".into(), "2026-11-06".into(), "2026-11-19".into()]),
            ("junk".to_string(), vec!["昨天".into()]),
        ]));
        s.prune(today);
        assert!(!s.0.contains_key("old"), "{s:?}");
        assert!(!s.0.contains_key("junk"), "{s:?}");
        assert_eq!(s.0["mixed"], vec!["2026-11-06".to_string(), "2026-11-19".to_string()], "14 days back is kept");
    }

    #[test]
    fn seen_round_trips_and_missing_or_garbled_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let p = seen_path(dir.path());
        assert_eq!(p, dir.path().join("mail").join("seen.json"));
        assert_eq!(read_seen(&p), Seen::default());
        let mut s = Seen::default();
        s.mark("abc", day(2026, 11, 1));
        write_seen(&p, &s).unwrap();
        assert_eq!(read_seen(&p), s);
        assert!(!p.with_extension("json.tmp").exists());
        let raw = std::fs::read_to_string(&p).unwrap();
        assert_eq!(raw, r#"{"abc":["2026-11-01"]}"#, "only hashes and dates on disk");
        std::fs::write(&p, "{not json").unwrap();
        assert_eq!(read_seen(&p), Seen::default());
    }
}
