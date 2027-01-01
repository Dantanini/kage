
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use teloxide::payloads::SendMessageSetters;
use teloxide::types::ChatId;
use tracing::{info, warn};

use crate::bot::outbound::Tg;
use crate::config::RoleSpec;
use crate::mail::delivery::{self, Plan};
use crate::mail::pick::Depth;

pub type Picker = Arc<dyn Fn(Depth, String) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync>;

/// The picker the loop runs: each prompt is one `mail::pick::run_pick` call
/// on the Claude CLI at `claude` — a call that cannot use any tool, on the
/// model and effort of the read's depth — and what it used is logged under
/// `agent`.
pub fn tool_free_picker(claude: PathBuf, agent: String) -> Picker {
    Arc::new(move |depth, prompt| {
        let (claude, agent) = (claude.clone(), agent.clone());
        Box::pin(async move { crate::mail::pick::run_pick(&claude, &agent, depth, &prompt).await })
    })
}

/// How often the loop looks at the clock.
pub const TICK: Duration = Duration::from_secs(300);

/// The owner's private chat: in Telegram a private chat's id is the user's
/// id. `None` when the owner role has no `user_id` — then there is nowhere
/// private to send and the loop is not started.
pub fn owner_dm(roles: &HashMap<String, RoleSpec>) -> Option<i64> {
    roles.values().find(|r| r.full_access).and_then(|r| r.user_id)
}

/// The owner, pressing in his own private chat → his role name. Anyone else,
/// anywhere else → `None` (the group goes through the ordinary role check).
pub fn owner_in_dm(chat_id: i64, user_id: Option<i64>, roles: &HashMap<String, RoleSpec>) -> Option<String> {
    let uid = user_id?;
    if chat_id != uid {
        return None;
    }
    roles
        .iter()
        .find(|(_, r)| r.full_access && r.user_id == Some(uid))
        .map(|(name, _)| name.clone())
}

/// Forever: look at the clock every [`TICK`]. `agent` is whose calendars the
/// proposals may use (and who is named as proposing them); `claude` is the
/// CLI the mail is judged with. The loop builds its own picker, so a caller
/// can choose the binary and nothing else about how the mail is judged.
pub async fn run(bot: Tg, data_dir: PathBuf, chat: i64, agent: String, claude: PathBuf) {
    let picker = tool_free_picker(claude, agent.clone());
    let at = delivery::digest_at(std::env::var(delivery::DIGEST_AT_ENV).ok().as_deref());
    info!(target: "kage::mail", at = %at.format("%H:%M"), "mail digest loop started");
    loop {
        wake(&bot, &data_dir, chat, &agent, &picker, at, Utc::now()).await;
        tokio::time::sleep(TICK).await;
    }
}

async fn wake(
    bot: &Tg,
    data_dir: &std::path::Path,
    chat: i64,
    agent: &str,
    picker: &Picker,
    at: chrono::NaiveTime,
    now: DateTime<Utc>,
) {
    let tz = crate::cron::taipei_offset();
    let path = delivery::record_path(data_dir);
    let record = delivery::read_record(&path);
    if !delivery::due(now, &record, at, &tz) {
        return;
    }
    // Set once the failure notice has really gone out (see the end).
    let mut failure_told = false;
    // One read a day is the full one; the others are light and leave the
    // promotions for it, so a full read also fetches those — from the last
    // full read on. Nothing of them is kept on disk in between.
    let depth = delivery::depth(now, &record, at, &tz);
    let since = delivery::window_start(now, &record);
    let fetched = crate::mail::fetch_recent(data_dir, since).await;
    let oldest = delivery::promotions_from(depth, now, &record, since);
    let fetched = crate::mail::with_held_promotions(data_dir, fetched, oldest, since).await;
    let seen_path = crate::mail::seen::seen_path(data_dir);
    let seen = crate::mail::seen::read_seen(&seen_path);
    let (plan, remember, mut seen_next) = delivery::pick_and_plan(
        fetched,
        now,
        &record,
        &seen,
        &tz,
        depth,
        |p| picker(depth, p),
        |q, more| crate::mail::search(data_dir, q, since, more),
    )
    .await;
    match plan {
        Plan::Off => return,
        Plan::Quiet => info!(target: "kage::mail", "mail read, nothing worth a message"),
        Plan::Send { text, ideas, picked } => {
            // Kept for 總管 to answer 「今天有什麼信」 (no snippet, no body).
            let day = now.with_timezone(&tz).date_naive();
            if let Err(e) = crate::mail::pick::write_picked(&crate::mail::pick::picked_path(data_dir, day), &picked) {
                warn!(target: "kage::mail", "picked mail record not written: {e}");
            }
            let (made, rejects) = if ideas.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                crate::calendar::register_proposals(agent, ideas, now)
            };
            for r in rejects {
                info!(target: "kage::mail", "calendar idea not proposed: {r}");
            }
            let text = delivery::compose(&text, made.len());
            // Sent on kage's own initiative, so at night it makes no sound —
            // judged by the clock at the moment of sending, not by when the
            // read began (a read that starts at 22:59 may end in the night).
            let silent = delivery::silent(Utc::now(), &tz);
            match bot.send(ChatId(chat), text).disable_notification(silent).await {
                Ok(_) => info!(target: "kage::mail", ideas = made.len(), silent, "mail digest sent privately"),
                Err(e) => {
                    warn!(target: "kage::mail", "mail digest not sent (has he opened a private chat with the bot?): {e}");
                    // He was told nothing today, so nothing counts toward a
                    // routine streak .
                    seen_next = None;
                }
            }
            if !made.is_empty() {
                crate::bot::teloxide_runner::post_calendar_proposals(bot, chat, None, &made, silent).await;
            }
        }
        Plan::Failed(text) => {
            warn!(target: "kage::mail", "mail not read: {text}");
            let silent = delivery::silent(Utc::now(), &tz);
            match bot.send(ChatId(chat), text).disable_notification(silent).await {
                Ok(_) => failure_told = true,
                // Not told → the next slot's failure is still news.
                Err(e) => warn!(target: "kage::mail", "mail failure notice not sent: {e}"),
            }
        }
        Plan::StillFailing => warn!(target: "kage::mail", "mail not read again; he was already told today"),
    }
    if let Some(s) = seen_next {
        if let Err(e) = crate::mail::seen::write_seen(&seen_path, &s) {
            warn!(target: "kage::mail", "mail seen record not written: {e}");
        }
    }
    if let Some(r) = remember {
        let r = if failure_told { delivery::failure_told(r, now) } else { r };
        if let Err(e) = delivery::write_record(&path, &r) {
            warn!(target: "kage::mail", "mail record not written: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roles() -> HashMap<String, RoleSpec> {
        let mut m = HashMap::new();
        m.insert(
            "owner".to_string(),
            RoleSpec { chat_id: -100, user_id: Some(11), full_access: true, ..Default::default() },
        );
        m.insert(
            "partner".to_string(),
            RoleSpec { chat_id: -100, user_id: Some(22), full_access: false, ..Default::default() },
        );
        m
    }

    #[test]
    fn digest_goes_to_the_owners_private_chat() {
        assert_eq!(owner_dm(&roles()), Some(11), "private chat id = his user id, not the group");
        let mut no_uid = roles();
        no_uid.get_mut("owner").unwrap().user_id = None;
        assert_eq!(owner_dm(&no_uid), None, "no user id → nowhere private to send");
    }

    /// Every four hours, each slot once: the wake asks `delivery::due` before
    /// it reads anything, and the attempt it records is this wake's `now` —
    /// what `due` compares the slot against.
    #[test]
    fn a_wake_reads_only_when_its_slot_is_due() {
        let me = prod(include_str!("mail_digest.rs"));
        let wake = body_of(&me, &["async fn ", "wake("].concat());
        let gate = wake
            .find(&["if !delivery::", "due(now, &record, at, &tz) {\n        return;"].concat())
            .expect("a wake outside a due slot returns at once");
        let read = wake.find(&["mail::", "fetch_recent("].concat()).expect("reads mail");
        assert!(gate < read, "the slot is checked before Gmail is read");
        assert_eq!(wake.matches(&["mail::", "fetch_recent("].concat()).count(), 1, "one read per wake");
        let run = body_of(&me, &["pub async fn ", "run("].concat());
        assert!(
            run.contains(&["wake(&bot, &data_dir, chat, &agent, &picker, at, ", "Utc::now())"].concat()),
            "every wake is judged by the clock, from the configured digest time"
        );
    }

    /// Nothing left after the fixed rules → the model is not called: a wake
    /// reaches the model in one place only, as the closure it hands to
    /// `delivery::pick_and_plan`, which asks nothing when there is nothing to
    /// judge (`a_read_with_nothing_left_to_judge_asks_nothing`).
    #[test]
    fn a_wake_with_nothing_to_judge_does_not_call_the_model() {
        let me = prod(include_str!("mail_digest.rs"));
        let wake = body_of(&me, &["async fn ", "wake("].concat());
        // Counted as a whole word, not as a call: a wake that renamed the
        // model (`let ask = picker;`) and called it elsewhere would name it a
        // third time. The two are its parameter and the closure handed on.
        let name = ["pick", "er"].concat();
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let named = |name: &str| {
            wake.match_indices(name)
                .filter(|(i, _)| {
                    !wake[..*i].chars().next_back().is_some_and(word) && !wake[i + name.len()..].chars().next().is_some_and(word)
                })
                .count()
        };
        assert_eq!(named(&name), 2, "the model is named as the parameter and in the one closure handed on, nowhere else");
        assert!(wake.contains(&[&name, ": &Picker,"].concat()), "one is the parameter");
        // The same for old mail: a wake looks it up nowhere but in the closure
        // it hands on, so a read with nothing to judge searches nothing either.
        assert_eq!(named(&["sea", "rch"].concat()), 1, "old mail is looked up in one place only");
        let handed = [
            "delivery::",
            "pick_and_plan(\n        fetched,\n        now,\n        &record,\n        &seen,\n        &tz,\n        depth,\n        |p| picker(depth, p),\n        |q, more| crate::mail::",
            "search(data_dir, q, since, more),\n    )",
        ]
        .concat();
        assert!(wake.contains(&handed), "both only through pick_and_plan, which decides whether to ask or look up");
    }

    /// What kage sends on its own during the night makes no sound. The
    /// clock is read when the message is sent — after the read and the model
    /// turn, which may carry a wake across the start of the night — and the
    /// calendar buttons follow the digest they sit under.
    #[test]
    fn what_a_wake_sends_at_night_is_silent() {
        let me = prod(include_str!("mail_digest.rs"));
        let wake = body_of(&me, &["async fn ", "wake("].concat());
        let sends = wake.matches(&["bot.", "send("].concat()).count();
        let decided_then_sent = [
            "let silent = delivery::",
            "silent(Utc::now(), &tz);\n            match bot.send(ChatId(chat), text)",
            ".disable_notification(silent)",
            ".await {",
        ]
        .concat();
        assert_eq!(
            (sends, wake.matches(&decided_then_sent).count()),
            (2, 2),
            "the digest and the failure notice each read the clock right before they go out"
        );
        assert_eq!(wake.matches(&["let ", "silent"].concat()).count(), 2, "and nothing rebinds the flag in between");
        assert!(!wake.contains(&["silent(", "now"].concat()), "never the time the read began");
        let planned = wake.find(&["delivery::", "pick_and_plan("].concat()).expect("plans");
        let first = wake.find(&decided_then_sent).expect("decided at the send");
        assert!(planned < first, "after the read and the model turn");
        assert!(
            wake.contains(&["post_calendar_", "proposals(bot, chat, None, &made, silent)", ".await;"].concat()),
            "the calendar buttons are posted the same way, and waited for"
        );
        // The calendar sender really passes the flag on to Telegram.
        let runner = prod(include_str!("teloxide_runner.rs"));
        let post = body_of(&runner, &["async fn ", "post_calendar_proposals("].concat());
        assert!(post.contains(&[".disable_", "notification(silent)"].concat()), "the flag reaches the request");
        let plain = body_of(&runner, &["async fn ", "send_calendar_proposals("].concat());
        assert!(
            plain.contains(&["post_calendar_", "proposals(bot, chat_id, thread_id, proposals, false)", ".await;"].concat()),
            "replies to someone asking keep their sound"
        );
    }

    /// Review of the four-hour PR, round 2: the source guard above only sees
    /// how the request is built. This runs the sender against a stand-in
    /// Telegram: every proposal really goes out, with its buttons, and with
    /// the sound that was asked for.
    #[tokio::test]
    async fn calendar_buttons_really_go_out_with_the_sound_asked_for() {
        use crate::bot::action_cards::tests::{request, respond};
        let proposal = |id: &str, day: &str, next: &str| crate::calendar::Proposal {
            id: id.into(),
            kind: Default::default(),
            calendar: "home".into(),
            event: crate::calendar::Event {
                start: day.into(),
                end: next.into(),
                all_day: true,
                summary: "電子帳單".into(),
                location: None,
                day_off: false,
                id: None,
                creator: None,
            },
            before: None,
            proposed_by: "assistant".into(),
            created_at: Utc::now(),
            status: crate::calendar::ProposalStatus::Pending,
        };
        // (posted through the plain sender?, silent asked for) → silent sent.
        for (plain, silent) in [(false, true), (false, false), (true, false)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let bot = Tg::new(teloxide::Bot::new("123:test").set_api_url(url.parse().unwrap()));
            // Answers for as long as it is asked, so a message too many is
            // counted as well as one too few.
            let got = Arc::new(std::sync::Mutex::new(Vec::new()));
            let log = got.clone();
            let server = tokio::spawn(async move {
                loop {
                    let (s, body) = request(&listener).await;
                    log.lock().unwrap().push(body);
                    let sent = r#"{"ok":true,"result":{"message_id":41,"date":1,"chat":{"id":-123,"type":"supergroup","title":"test"},"text":"card"}}"#;
                    respond(s, sent).await;
                }
            });
            let made = [proposal("p1", "2026-11-05", "2026-11-06"), proposal("p2", "2026-11-06", "2026-11-07")];
            let posting = async {
                if plain {
                    crate::bot::teloxide_runner::send_calendar_proposals(&bot, 11, None, &made).await;
                } else {
                    crate::bot::teloxide_runner::post_calendar_proposals(&bot, 11, None, &made, silent).await;
                }
            };
            // Every request is waited for, so once the sender is back all it
            // sent has been answered and kept.
            tokio::time::timeout(Duration::from_secs(5), posting).await.expect("the sender finishes");
            server.abort();
            let got = got.lock().unwrap().clone();
            assert_eq!(got.len(), 2, "one message per proposal, no more and no fewer: {got:?}");
            // Each card carries its own proposal's buttons, in the order given:
            // a press must confirm the event shown above it, not its neighbour.
            for (body, p) in got.iter().zip(&made) {
                let data: Vec<&str> = body["reply_markup"]["inline_keyboard"][0]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|b| b["callback_data"].as_str().unwrap())
                    .collect();
                let own = [
                    crate::calendar::CalendarCallback::Add(p.id.clone()).to_data(),
                    crate::calendar::CalendarCallback::Decline(p.id.clone()).to_data(),
                ];
                assert_eq!(data, own, "plain={plain}: {body}");
                assert!(data.iter().all(|d| d.ends_with(p.id.as_str())), "plain={plain}: {data:?}");
                let shown = crate::calendar::proposal_text(p, &crate::cron::taipei_offset());
                assert_eq!(body["text"].as_str().unwrap(), shown, "under that proposal's own text");
            }
            for body in &got {
                assert_eq!(body["chat_id"], 11, "{body}");
                assert!(body["text"].as_str().unwrap().contains("電子帳單"), "{body}");
                assert!(!body["reply_markup"]["inline_keyboard"][0].as_array().unwrap().is_empty(), "with its buttons: {body}");
                let sent_silent = body.get("disable_notification").and_then(|v| v.as_bool()).unwrap_or(false);
                assert_eq!(sent_silent, silent, "plain={plain}: {body}");
            }
        }
    }

    /// He counts as told only when the failure notice really went out: the
    /// flag is set in the send's success arm alone, and that flag is what
    /// marks the record before it is written.
    #[test]
    fn a_failure_counts_as_told_only_when_the_notice_went_out() {
        let me = prod(include_str!("mail_digest.rs"));
        let wake = body_of(&me, &["async fn ", "wake("].concat());
        assert!(wake.contains(&["let mut failure_told ", "= false;"].concat()), "starts as not told");
        let set = ["failure_told ", "= true"].concat();
        assert_eq!(wake.matches(&set).count(), 1, "set in one place");
        let arm = wake.find(&["Plan::", "Failed(text) => {"].concat()).expect("the failure arm");
        let ok = wake[arm..].find(&["Ok(_) => ", "failure_told = true,"].concat()).expect("set when the send succeeded") + arm;
        let still = wake.find(&["Plan::", "StillFailing =>"].concat()).expect("the repeat arm");
        assert!(arm < ok && ok < still, "inside the failure arm's send");
        let mark = wake
            .find(&["let r = if failure_told { delivery::", "failure_told(r, now) } else { r };"].concat())
            .expect("the record is marked from that flag");
        let write = wake.find(&["delivery::", "write_record(&path, &r)"].concat()).expect("and then written");
        assert!(still < mark && mark < write, "marked before the record is written");
    }

    /// A failure that repeats is logged, not sent again.
    #[test]
    fn a_repeated_failure_sends_nothing() {
        let me = prod(include_str!("mail_digest.rs"));
        let wake = body_of(&me, &["async fn ", "wake("].concat());
        let arm = wake.find(&["Plan::", "StillFailing => warn!("].concat()).expect("the repeat is only logged");
        let rest = &wake[arm..];
        let end = rest.find("\n    }\n").expect("end of the match");
        assert!(!rest[..end].contains(&["bot.", "send("].concat()), "nothing is sent for it");
    }

    #[test]
    fn only_the_owner_in_his_own_private_chat_passes() {
        assert_eq!(owner_in_dm(11, Some(11), &roles()).as_deref(), Some("owner"));
        // The partner pressing in her own private chat: not this door.
        assert_eq!(owner_in_dm(22, Some(22), &roles()), None);
        // The owner in the group is the ordinary path, not this one.
        assert_eq!(owner_in_dm(-100, Some(11), &roles()), None);
        // Someone else's press in his chat (cannot happen in TG, but forged
        // data must not pass): chat and presser differ.
        assert_eq!(owner_in_dm(11, Some(33), &roles()), None);
        assert_eq!(owner_in_dm(11, None, &roles()), None);
    }

    /// A local stand-in for the token endpoint, Gmail and Telegram. Every
    /// request line is kept — a message sent through the bot with its body
    /// on the next line; a fresh read lists one new bill, any other search
    /// one old one; a search of the Promotions tab one promotion (`promo1`)
    /// and that old bill, then a second page with one more (`promo2`).
    async fn gmail_stand_in() -> (String, Arc<std::sync::Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        gmail_stand_in_listing("new1").await
    }

    /// The same stand-in with `fresh` as the one message a fresh read lists:
    /// `new1` is a bill, `cal1` a calendar notice, `promo1` a promotion.
    async fn gmail_stand_in_listing(fresh: &'static str) -> (String, Arc<std::sync::Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buf = [0u8; 4096];
                let (line, sent) = loop {
                    let n = s.read(&mut buf).await.unwrap();
                    bytes.extend_from_slice(&buf[..n]);
                    let Some(at) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
                        assert!(n > 0, "request cut short");
                        continue;
                    };
                    let head = String::from_utf8_lossy(&bytes[..at]).to_string();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                        .unwrap_or(0);
                    if bytes.len() >= at + 4 + len {
                        break (head.lines().next().unwrap().to_string(), String::from_utf8_lossy(&bytes[at + 4..]).to_string());
                    }
                    assert!(n > 0, "request body cut short");
                };
                let path = line.split(' ').nth(1).unwrap().to_string();
                let message = |id: &str, from: &str, subject: &str| {
                    serde_json::json!({
                        "id": id, "internalDate": "1773108000000", "labelIds": ["INBOX"], "snippet": "應繳金額請見明細",
                        "payload": {"headers": [{"name": "From", "value": from}, {"name": "Subject", "value": subject}]}
                    })
                    .to_string()
                };
                let promotion = |id: &str, subject: &str| {
                    serde_json::json!({
                        "id": id, "internalDate": "1773000000000", "labelIds": ["CATEGORY_PROMOTIONS"], "snippet": "全館 8 折",
                        "payload": {"headers": [{"name": "From", "value": "Store <sale@example.com>"}, {"name": "Subject", "value": subject}]}
                    })
                    .to_string()
                };
                let shop = "Shop <billing@example.com>";
                let body = if path.starts_with("/token") {
                    r#"{"access_token":"t"}"#.to_string()
                } else if path.starts_with("/messages/new1") {
                    message("new1", shop, "本期帳單 1,280 元")
                } else if path.starts_with("/messages/old1") {
                    message("old1", shop, "上期帳單 990 元")
                } else if path.starts_with("/messages/cal1") {
                    message("cal1", "Calendar <calendar-notification@google.com>", "通知：帳單繳費")
                } else if path.starts_with("/messages/promo1") {
                    promotion("promo1", "週末特價")
                } else if path.starts_with("/messages/promo2") {
                    promotion("promo2", "點數月底到期")
                } else if path.starts_with("/messages?") && path.contains("q=category") && path.contains("pageToken=p2") {
                    r#"{"messages":[{"id":"promo2"}]}"#.to_string()
                } else if path.starts_with("/messages?") && path.contains("q=category") {
                    // The Promotions tab over a stretch already read, in two
                    // pages: one promotion and one mail that is not a
                    // promotion at all, then another promotion.
                    r#"{"messages":[{"id":"promo1"},{"id":"old1"}],"nextPageToken":"p2"}"#.to_string()
                } else if path.starts_with("/messages?") && path.contains("q=after") {
                    serde_json::json!({"messages": [{"id": fresh}]}).to_string()
                } else if path.starts_with("/messages?") {
                    r#"{"messages":[{"id":"old1"}]}"#.to_string()
                } else if path.starts_with("/bot") {
                    r#"{"ok":true,"result":{"message_id":41,"date":1,"chat":{"id":11,"type":"private","first_name":"t"},"text":"sent"}}"#.to_string()
                } else {
                    r#"{"ok":false,"description":"not expected"}"#.to_string()
                };
                log.lock().unwrap().push(if path.starts_with("/bot") { format!("{line}\n{sent}") } else { line });
                let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(reply.as_bytes()).await;
            }
        });
        (base, seen, server)
    }

    /// The text of every message sent through the bot, in order.
    fn sent_texts(lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .filter_map(|l| l.split_once('\n'))
            .filter(|(line, _)| line.to_lowercase().contains("/sendmessage"))
            .map(|(_, body)| {
                let body: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"));
                body["text"].as_str().expect("a text message").to_string()
            })
            .collect()
    }

    /// The searches a request line carried (`q=`), in order.
    fn searches(lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .filter(|l| l.starts_with("GET /messages?"))
            .map(|l| {
                let url = reqwest::Url::parse(&format!("http://stand-in{}", l.split(' ').nth(1).unwrap())).unwrap();
                let q = url.query_pairs().find(|(k, _)| k == "q").expect("a search").1.to_string();
                q
            })
            .collect()
    }

    /// A whole wake against a stand-in mailbox: the search the model asked
    /// for is the one Gmail gets — the model's own words, cut at the start of
    /// this read — and what it finds is what the model is shown next. The
    /// source guard below only sees how the call is written; this runs it
    /// .
    #[tokio::test]
    async fn a_wake_sends_the_models_own_search_to_gmail_and_shows_it_the_result() {
        use chrono::TimeZone;
        let (base, requests, server) = gmail_stand_in().await;
        let dir = tempfile::tempdir().unwrap();
        let credential = dir.path().join("grant.json");
        std::fs::write(
            &credential,
            serde_json::json!({"client_id": "c", "client_secret": "s", "refresh_token": "r", "token_uri": format!("{base}/token")}).to_string(),
        )
        .unwrap();
        let _real_again = crate::mail::test_endpoint::set(credential, format!("{base}/messages"));
        let bot = Tg::new(teloxide::Bot::new("123:test").set_api_url(base.parse().unwrap()));
        let prompts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let asked = prompts.clone();
        let picker: Picker = Arc::new(move |_, prompt| {
            let asked = asked.clone();
            Box::pin(async move {
                let mut asked = asked.lock().unwrap();
                asked.push(prompt);
                Ok(if asked.len() == 1 { "查｜帳單 from:billing@example.com".to_string() } else { "無".to_string() })
            })
        });
        let now = Utc.with_ymd_and_hms(2026, 3, 10, 2, 0, 0).unwrap();
        let since = delivery::window_start(now, &delivery::Record::default());
        let midnight = chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap();

        wake(&bot, dir.path(), 11, "agent", &picker, midnight, now).await;

        server.abort();
        let requests = requests.lock().unwrap().clone();
        assert_eq!(
            searches(&requests),
            vec![crate::mail::list_query(since), crate::mail::search_query("帳單 from:billing@example.com", since)],
            "one fresh read, then the model's own search, both cut at the same moment: {requests:?}"
        );
        let prompts = prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2, "asked again once, with what was found");
        assert!(prompts[0].contains("本期帳單 1,280 元") && !prompts[0].contains("上期帳單 990 元"), "{}", prompts[0]);
        assert!(prompts[1].contains("上期帳單 990 元"), "the old mail found reaches the second ask: {}", prompts[1]);
        assert!(!requests.iter().any(|l| l.contains("/bot")), "「無」 sends nothing: {requests:?}");
        assert!(delivery::record_path(dir.path()).exists(), "the read is recorded");
    }

    /// A whole wake against a mailbox whose only new mail is a calendar
    /// notice: the notice is read, the fixed rules drop it, and with nothing
    /// left to judge Gmail is asked nothing more — no search of old mail by
    /// any route — and the model is not asked at all. The source guard counts
    /// one way of writing the lookup; this counts what Gmail received (review
    /// of the follow-up, round 3).
    #[tokio::test]
    async fn a_wake_with_only_a_calendar_notice_asks_gmail_nothing_more() {
        use chrono::TimeZone;
        let (base, requests, server) = gmail_stand_in_listing("cal1").await;
        let dir = tempfile::tempdir().unwrap();
        let credential = dir.path().join("grant.json");
        std::fs::write(
            &credential,
            serde_json::json!({"client_id": "c", "client_secret": "s", "refresh_token": "r", "token_uri": format!("{base}/token")}).to_string(),
        )
        .unwrap();
        let _real_again = crate::mail::test_endpoint::set(credential, format!("{base}/messages"));
        let bot = Tg::new(teloxide::Bot::new("123:test").set_api_url(base.parse().unwrap()));
        let prompts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let asked = prompts.clone();
        let picker: Picker = Arc::new(move |_, prompt| {
            let asked = asked.clone();
            Box::pin(async move {
                asked.lock().unwrap().push(prompt);
                Ok("無".to_string())
            })
        });
        let now = Utc.with_ymd_and_hms(2026, 3, 10, 2, 0, 0).unwrap();
        let since = delivery::window_start(now, &delivery::Record::default());
        let midnight = chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap();

        wake(&bot, dir.path(), 11, "agent", &picker, midnight, now).await;

        server.abort();
        let requests = requests.lock().unwrap().clone();
        assert!(requests.iter().any(|l| l.starts_with("GET /messages/cal1")), "the notice itself was read: {requests:?}");
        assert_eq!(searches(&requests), vec![crate::mail::list_query(since)], "the fresh read and no other search: {requests:?}");
        assert_eq!(
            requests.iter().filter(|l| l.contains("/messages")).count(),
            2,
            "Gmail hears the list and the one notice, nothing else: {requests:?}"
        );
        assert!(prompts.lock().unwrap().is_empty(), "nothing to judge, so the model is not asked");
        assert!(!requests.iter().any(|l| l.contains("/bot")), "and nothing is sent: {requests:?}");
        assert!(delivery::record_path(dir.path()).exists(), "the read is still recorded");
    }

    /// Production source with the test module cut off and comments stripped.
    fn prod(src: &str) -> String {
        let marker = ["#[cfg", "(test)]"].concat();
        let cut = src.find(&marker).map(|i| &src[..i]).unwrap_or(src);
        cut.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn body_of<'a>(src: &'a str, head: &str) -> &'a str {
        let start = src.find(head).unwrap_or_else(|| panic!("{head} not found"));
        let rest = &src[start + head.len()..];
        let end = rest.find("\nasync fn ").or_else(|| rest.find("\npub async fn ")).or_else(|| rest.find("\nfn ")).unwrap_or(rest.len());
        &rest[..end]
    }

    #[test]
    fn main_starts_the_loop_for_the_owners_private_chat() {
        let main = prod(include_str!("../main.rs"));
        let spawn = ["mail_digest::", "run("].concat();
        assert!(main.contains(&spawn), "main.rs must spawn the mail digest loop");
        let dm = ["mail_digest::", "owner_dm("].concat();
        assert!(main.contains(&dm), "main.rs must aim it at the owner's private chat");
    }

    #[test]
    fn the_button_gate_lets_the_owners_private_calendar_press_through() {
        let runner = prod(include_str!("teloxide_runner.rs"));
        let gate = body_of(&runner, &["async fn ", "handle_callback_query("].concat());
        let door = ["mail_digest::", "owner_in_dm("].concat();
        let reg = ["is_registered", "_user("].concat();
        let d = gate.find(&door).expect("the callback gate must consult owner_in_dm");
        let r = gate.find(&reg).expect("the callback gate still checks registration");
        assert!(d < r, "the private-chat door is decided before the registration wall");
        // Calendar only: the door is tied to a parsed calendar callback.
        let cal = ["CalendarCallback::", "from_data"].concat();
        assert!(gate[..r].contains(&cal), "the door is for calendar buttons only");
        // The wall actually honours the door (a computed-but-unused flag
        // would leave the private press dropped).
        let wall = ["if !owner_private_calendar && !crate::bot::", "is_registered_user("].concat();
        assert!(gate.contains(&wall), "the registration wall must be skipped only through the door");
        // And the presser is named as the owner, not by first name.
        let click = body_of(&runner, &["async fn ", "handle_calendar_click("].concat());
        assert!(click.contains(&door), "a private press is credited to the owner's role");
    }

    #[test]
    fn a_wake_reads_plans_sends_proposes_and_records() {
        let me = prod(include_str!("mail_digest.rs"));
        let wake = body_of(&me, &["async fn ", "wake("].concat());
        let order = [
            ["delivery::", "due("].concat(),
            ["mail::", "fetch_recent("].concat(),
            ["delivery::", "pick_and_plan("].concat(),
            ["register_", "proposals("].concat(),
            ["post_calendar_", "proposals(bot, chat, None, &made, silent).", "await;"].concat(),
            ["delivery::", "write_record("].concat(),
        ];
        let mut at = 0;
        for needle in &order {
            let i = wake[at..].find(needle.as_str()).unwrap_or_else(|| panic!("wake() must call {needle} (in this order)"));
            at += i;
        }
        let window = ["delivery::", "window_start("].concat();
        assert!(wake.contains(&window), "the read uses the planned window");
    }

    #[test]
    fn a_wake_reads_the_seen_record_hands_it_to_plan_and_writes_it_back() {
        let me = prod(include_str!("mail_digest.rs"));
        let wake = body_of(&me, &["async fn ", "wake("].concat());
        let read = wake.find(&["seen::", "read_seen(&seen_path)"].concat()).expect("wake() reads seen.json");
        let path = wake.find(&["seen::", "seen_path(data_dir)"].concat()).expect("from the data dir");
        let plan = wake
            .find(&["delivery::", "pick_and_plan(\n        fetched,\n        now,\n        &record,\n        &seen,"].concat())
            .expect("pick_and_plan() gets the seen record that was read");
        let write = wake
            .find(&["seen::", "write_seen(&seen_path, &s)"].concat())
            .expect("wake() writes the updated seen record");
        assert!(path < read && read < plan && plan < write, "path → read → plan → write");
        let taken = ["let (plan, remember, mut ", "seen_next) ="].concat();
        assert!(wake.contains(&taken), "the update plan returns is the one kept");
        let only = ["if let Some(s) = ", "seen_next {"].concat();
        let only_at = wake.find(&only).expect("written only when plan says so (not after a failed read)");
        // A digest that did not reach him counts for nothing (review of #353).
        let send = wake.find(&["bot.send(ChatId(chat), ", "text)"].concat()).expect("sends the digest");
        let drop = wake.find(&["seen_next ", "= None;"].concat()).expect("a failed send drops the seen update");
        let buttons = wake.find(&["if !made.", "is_empty() {"].concat()).expect("buttons after the send");
        assert!(send < drop && drop < buttons && drop < only_at, "dropped in the send's failure arm, before the write");
    }

    #[test]
    fn the_message_counts_only_the_proposals_actually_made() {
        let me = prod(include_str!("mail_digest.rs"));
        let wake = body_of(&me, &["async fn ", "wake("].concat());
        let reg = wake.find(&["register_", "proposals("].concat()).expect("registers the ideas");
        let compose = wake
            .find(&["delivery::", "compose(&text, made.len())"].concat())
            .expect("the line counts the proposals made");
        let send = wake.find(&["bot.send(ChatId(chat), ", "text)"].concat()).expect("sends the digest");
        assert!(reg < compose && compose < send, "register → compose → send");
        // The buttons follow when there are proposals (not when there are none).
        let any = wake.find(&["if !made.", "is_empty() {"].concat()).expect("buttons only for proposals made");
        let buttons = wake
            .find(&["post_calendar_", "proposals(bot, chat, None, &made, silent)", ".await;"].concat())
            .expect("posts what was made, and waits for it");
        assert!(send < any && any < buttons, "send → (proposals made?) → buttons");
    }

    #[test]
    fn a_wake_asks_the_picker_and_keeps_what_was_picked() {
        let me = prod(include_str!("mail_digest.rs"));
        let wake = body_of(&me, &["async fn ", "wake("].concat());
        let fetch = wake.find(&["mail::", "fetch_recent("].concat()).expect("reads mail");
        let bind = ["let (plan, remember, mut seen_next) = ", "delivery::pick_and_plan("].concat();
        let ask = wake.find(&bind).expect("the plan acted on is pick_and_plan's own result");
        assert!(fetch < ask, "fetch → pick and plan");
        let call = &wake[ask..];
        let call = &call[..call.find(".await").expect("awaited")];
        assert!(call.contains(&["|p| ", "picker(depth, p)"].concat()), "the model asked is the picker, at this read's depth: {call}");
        assert!(call.contains(&["&tz,\n        ", "depth,\n"].concat()), "and the plan is made at the same depth: {call}");
        assert!(call.contains(&["crate::mail::", "search(data_dir, q, since, more)"].concat()), "kage searches, before this read: {call}");
        // The depth is decided once, from the record as it was read, and the
        // same one bounds the promotions fetched, the plan and the model.
        let decided = ["let depth = ", "delivery::depth(now, &record, at, &tz);"].concat();
        let depth_at = wake.find(&decided).expect("the read's depth comes from delivery::depth");
        assert_eq!(wake.matches(&["let ", "depth"].concat()).count(), 1, "decided once");
        let from = ["let oldest = ", "delivery::promotions_from(depth, now, &record, since);"].concat();
        let from_at = wake.find(&from).expect("where a full read's promotions start");
        assert_eq!(wake.matches(&["let ", "oldest"].concat()).count(), 1, "one start");
        let held = ["let fetched = crate::mail::", "with_held_promotions(data_dir, fetched, oldest, since).await;"].concat();
        let held_at = wake.find(&held).expect("the promotions light reads left are fetched into the read");
        assert!(depth_at < fetch && fetch < from_at && from_at < held_at && held_at < ask, "depth → read → held promotions → pick");
        let window = wake.find(&["let since = ", "delivery::window_start("].concat()).expect("the read's window");
        assert!(window < fetch, "the same window bounds the read and the searches");
        // The very same cut, untouched: the read starts where the searches
        // end, so no mail is both a candidate and an old hit (review of #384).
        assert_eq!(wake.matches("let since").count(), 1, "one cut");
        let read = ["let fetched = crate::mail::", "fetch_recent(data_dir, since).await;"].concat();
        assert!(wake.contains(&read), "the read uses the cut as it is");
        // Nothing may stand between the result and the match on it.
        assert_eq!(wake.matches("let (plan").count(), 1, "one binding of the plan");
        for shadow in [["let ", "plan "].concat(), ["let ", "pick "].concat(), ["plan ", "= "].concat()] {
            assert!(!wake.contains(&shadow), "no rebinding: {shadow}");
        }
        assert!(!wake.contains(&["picker(", "prompt)"].concat()), "no direct ask that skips the lookups");
        let plan = wake.find(&["match ", "plan {"].concat()).expect("acts on the plan");
        assert!(ask < plan);
        let keep = wake
            .find(&["pick::", "write_picked(&crate::mail::pick::picked_path(data_dir, day), &picked)"].concat())
            .expect("the picks are written to mail/picked/<date>.json");
        assert!(plan < keep);
        let run = body_of(&me, &["pub async fn ", "run("].concat());
        assert!(run.contains(&["&", "picker, at"].concat()), "run hands its picker to every wake");
        let own = ["let picker = ", "tool_free_picker(claude, agent.clone());"].concat();
        assert!(run.contains(&own), "and that picker is the tool-free one, built on the CLI it was given");
        assert_eq!(run.matches(&["let ", "picker"].concat()).count(), 1, "bound once, never replaced");
    }

    /// The picker the loop builds for itself, run for a whole wake against a
    /// stand-in mailbox and a stand-in CLI: the mail that was read reaches
    /// the CLI on stdin, the CLI's answer is what the digest says, and what
    /// the call used is in the usage log under the loop's agent. A picker
    /// that answers without running the CLI, or drops the call it built,
    /// fails here.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_loops_own_picker_runs_the_cli_and_its_answer_is_what_is_sent() {
        use chrono::TimeZone;
        use std::os::unix::fs::PermissionsExt;
        let (base, requests, server) = gmail_stand_in().await;
        let dir = tempfile::tempdir().unwrap();
        let credential = dir.path().join("grant.json");
        std::fs::write(
            &credential,
            serde_json::json!({"client_id": "c", "client_secret": "s", "refresh_token": "r", "token_uri": format!("{base}/token")}).to_string(),
        )
        .unwrap();
        let _real_again = crate::mail::test_endpoint::set(credential, format!("{base}/messages"));
        let bot = Tg::new(teloxide::Bot::new("123:test").set_api_url(base.parse().unwrap()));
        let got = dir.path().join("prompt.txt");
        let cli = dir.path().join("claude");
        std::fs::write(
            &cli,
            format!(
                "#!/usr/bin/env python3\nimport sys,json\nopen({:?},'w').write(sys.stdin.read())\nprint(json.dumps({{'result':'1｜這期要繳｜去繳費｜無','is_error':False,'total_cost_usd':0.75}}))\n",
                got.to_str().unwrap()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let log = crate::usage::test_capture::start();
        let picker = tool_free_picker(cli, "agent".to_string());
        let now = Utc.with_ymd_and_hms(2026, 3, 10, 2, 0, 0).unwrap();
        let midnight = chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap();

        wake(&bot, dir.path(), 11, "agent", &picker, midnight, now).await;

        server.abort();
        let prompt = std::fs::read_to_string(&got).expect("the CLI was run and given a prompt");
        assert!(prompt.contains("本期帳單 1,280 元"), "the mail that was read is what the CLI judges: {prompt}");
        let sent = sent_texts(&requests.lock().unwrap());
        assert_eq!(sent.len(), 1, "one digest: {sent:?}");
        assert!(sent[0].contains("這期要繳") && sent[0].contains("去繳費"), "the CLI's answer is what he is told: {}", sent[0]);
        let seen = log.seen();
        assert_eq!(seen.iter().map(|u| (u.agent.as_str(), u.cost_usd)).collect::<Vec<_>>(), vec![("agent", Some(0.75))]);
    }

    /// A record whose last full read was at `full` and whose last read of
    /// any kind was at `read`, written where the wake looks for it.
    fn recorded(dir: &std::path::Path, full: DateTime<Utc>, read: DateTime<Utc>) {
        let r = delivery::Record {
            attempted: Some(read),
            covered: Some(read),
            failure_told: None,
            full: Some(full),
            promotions: Some(full),
        };
        delivery::write_record(&delivery::record_path(dir), &r).unwrap();
    }

    fn grant(dir: &std::path::Path, base: &str) -> crate::mail::test_endpoint::Reset {
        let credential = dir.join("grant.json");
        std::fs::write(
            &credential,
            serde_json::json!({"client_id": "c", "client_secret": "s", "refresh_token": "r", "token_uri": format!("{base}/token")}).to_string(),
        )
        .unwrap();
        crate::mail::test_endpoint::set(credential, format!("{base}/messages"))
    }

    /// A picker that notes the depth and prompt of every ask and answers
    /// from `answers` in turn (「無」 when they run out).
    #[allow(clippy::type_complexity)]
    fn noting(answers: &'static [&'static str]) -> (Picker, Arc<std::sync::Mutex<Vec<(Depth, String)>>>) {
        let asks = Arc::new(std::sync::Mutex::new(Vec::<(Depth, String)>::new()));
        let asked = asks.clone();
        let picker: Picker = Arc::new(move |depth, prompt| {
            let asked = asked.clone();
            Box::pin(async move {
                let mut asked = asked.lock().unwrap();
                asked.push((depth, prompt));
                Ok(answers.get(asked.len() - 1).unwrap_or(&"無").to_string())
            })
        });
        (picker, asks)
    }

    /// A whole wake later the same day as a full read: it is a light one.
    /// The model is asked at that depth, once, with a prompt that offers no
    /// lookup; Gmail hears the fresh read and nothing else — no Promotions
    /// tab, and no search even though the answer asks for one; and the day's
    /// full read stays where it was.
    #[tokio::test]
    async fn a_wake_after_the_days_full_read_is_light_all_the_way() {
        use chrono::TimeZone;
        let (base, requests, server) = gmail_stand_in().await;
        let dir = tempfile::tempdir().unwrap();
        let _real_again = grant(dir.path(), &base);
        let bot = Tg::new(teloxide::Bot::new("123:test").set_api_url(base.parse().unwrap()));
        // 10:00 Taipei; the day began at 00:00 and its full read was at 01:00.
        let now = Utc.with_ymd_and_hms(2026, 3, 10, 2, 0, 0).unwrap();
        let full = Utc.with_ymd_and_hms(2026, 3, 9, 17, 0, 0).unwrap();
        recorded(dir.path(), full, full);
        let (picker, asks) = noting(&["查｜帳單"]);
        let midnight = chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap();

        wake(&bot, dir.path(), 11, "agent", &picker, midnight, now).await;

        server.abort();
        let asks = asks.lock().unwrap();
        assert_eq!(asks.iter().map(|(d, _)| *d).collect::<Vec<_>>(), vec![Depth::Light], "asked once, as a light read");
        assert!(asks[0].1.contains("本期帳單 1,280 元") && !asks[0].1.contains("查｜"), "{}", asks[0].1);
        let requests = requests.lock().unwrap().clone();
        assert_eq!(searches(&requests), vec![crate::mail::list_query(full)], "the fresh read and no other search: {requests:?}");
        let after = delivery::read_record(&delivery::record_path(dir.path()));
        assert_eq!((after.full, after.covered), (Some(full), Some(now)), "read, but not the day's full read");
    }

    /// A light wake whose only new mail is a promotion: the fixed rules
    /// leave it for the full read, so the model is not asked at all.
    #[tokio::test]
    async fn a_light_wake_with_only_a_promotion_asks_nothing() {
        use chrono::TimeZone;
        let (base, requests, server) = gmail_stand_in_listing("promo1").await;
        let dir = tempfile::tempdir().unwrap();
        let _real_again = grant(dir.path(), &base);
        let bot = Tg::new(teloxide::Bot::new("123:test").set_api_url(base.parse().unwrap()));
        let now = Utc.with_ymd_and_hms(2026, 3, 10, 2, 0, 0).unwrap();
        let full = Utc.with_ymd_and_hms(2026, 3, 9, 17, 0, 0).unwrap();
        recorded(dir.path(), full, full);
        let (picker, asks) = noting(&[]);
        let midnight = chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap();

        wake(&bot, dir.path(), 11, "agent", &picker, midnight, now).await;

        server.abort();
        let requests = requests.lock().unwrap().clone();
        assert!(requests.iter().any(|l| l.starts_with("GET /messages/promo1")), "the promotion was read: {requests:?}");
        assert!(asks.lock().unwrap().is_empty(), "and left for the full read");
        assert!(!requests.iter().any(|l| l.contains("/bot")), "nothing is sent: {requests:?}");
    }

    /// A whole wake that is the day's first: a full read. Besides the fresh
    /// mail, Gmail is asked for the Promotions tab since the last full read
    /// — what the light reads in between left — and the promotion found
    /// there is judged with the fresh mail, while the other mail that search
    /// returned is not. The model is asked as a full read; its lookup covers
    /// everything before this read's fresh window; and the read becomes the
    /// day's full one.
    #[tokio::test]
    async fn the_days_first_wake_is_full_and_judges_the_promotions_left_since_the_last_one() {
        use chrono::TimeZone;
        let (base, requests, server) = gmail_stand_in().await;
        let dir = tempfile::tempdir().unwrap();
        let _real_again = grant(dir.path(), &base);
        let bot = Tg::new(teloxide::Bot::new("123:test").set_api_url(base.parse().unwrap()));
        // 10:00 Taipei on the 10th. The last full read was on the 9th at
        // 01:00 Taipei; a light read followed on the 10th at 04:00 Taipei.
        let now = Utc.with_ymd_and_hms(2026, 3, 10, 2, 0, 0).unwrap();
        let last_full = Utc.with_ymd_and_hms(2026, 3, 8, 17, 0, 0).unwrap();
        let last_read = Utc.with_ymd_and_hms(2026, 3, 9, 20, 0, 0).unwrap();
        recorded(dir.path(), last_full, last_read);
        let (picker, asks) = noting(&["查｜帳單", "無"]);
        let midnight = chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap();

        wake(&bot, dir.path(), 11, "agent", &picker, midnight, now).await;

        server.abort();
        let requests = requests.lock().unwrap().clone();
        assert_eq!(
            searches(&requests),
            vec![
                crate::mail::list_query(last_read),
                crate::mail::held_query(last_full, last_read),
                crate::mail::held_query(last_full, last_read),
                crate::mail::search_query("帳單", last_read),
            ],
            "the fresh read, both pages of the promotions held since the last full read, then the lookup of mail before this read: {requests:?}"
        );
        let pages: Vec<&String> = requests.iter().filter(|l| l.contains("q=category")).collect();
        assert!(!pages[0].contains("pageToken") && pages[1].contains("pageToken=p2"), "the second page is asked for by its token: {pages:?}");
        let lookup = requests.iter().filter(|l| l.starts_with("GET /messages?")).next_back().unwrap();
        assert!(
            lookup.contains(&format!("maxResults={}", crate::mail::pick::LOOKUP_RESULTS + 2)),
            "the lookup asks for two more than shown, one for each held promotion being judged: {lookup}"
        );
        let held = requests.iter().find(|l| l.contains("q=category")).expect("the held-promotions request");
        assert!(held.contains(&format!("maxResults={}", crate::mail::MAX_HELD)), "a day's worth, not one read's: {held}");
        let asks = asks.lock().unwrap();
        assert_eq!(asks.iter().map(|(d, _)| *d).collect::<Vec<_>>(), vec![Depth::Full, Depth::Full]);
        let first = &asks[0].1;
        assert!(first.contains("本期帳單 1,280 元") && first.contains("週末特價"), "fresh mail and the held promotion: {first}");
        assert!(first.contains("點數月底到期"), "the promotion on the second page too: {first}");
        assert!(!first.contains("上期帳單 990 元"), "mail that was not held back is not judged again: {first}");
        assert!(first.contains("查｜"), "a full read may look up old mail");
        let after = delivery::read_record(&delivery::record_path(dir.path()));
        assert_eq!(
            (after.full, after.promotions, after.covered),
            (Some(now), Some(now), Some(now)),
            "this read is the day's full one, and promotions are judged up to it"
        );
    }

    /// The loop's own picker, run for whole wakes against a stand-in CLI
    /// that notes how it was started: the day's first read starts it as the
    /// full model at the full effort, a later read as the light ones.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_reads_depth_is_the_model_and_effort_the_cli_is_started_with() {
        use chrono::TimeZone;
        use std::os::unix::fs::PermissionsExt;
        let now = Utc.with_ymd_and_hms(2026, 3, 10, 2, 0, 0).unwrap();
        let earlier_today = Utc.with_ymd_and_hms(2026, 3, 9, 17, 0, 0).unwrap();
        let midnight = chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap();
        for (full_read_today, model, effort) in [(false, "opus", "high"), (true, "sonnet", "medium")] {
            let (base, _requests, server) = gmail_stand_in().await;
            let dir = tempfile::tempdir().unwrap();
            let _real_again = grant(dir.path(), &base);
            let bot = Tg::new(teloxide::Bot::new("123:test").set_api_url(base.parse().unwrap()));
            if full_read_today {
                recorded(dir.path(), earlier_today, earlier_today);
            }
            let got = dir.path().join("args.json");
            let cli = dir.path().join("claude");
            std::fs::write(
                &cli,
                format!(
                    "#!/usr/bin/env python3\nimport sys,json\nsys.stdin.read()\njson.dump(sys.argv[1:],open({:?},'w'))\nprint(json.dumps({{'result':'無','is_error':False}}))\n",
                    got.to_str().unwrap()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
            let picker = tool_free_picker(cli, "agent".to_string());

            wake(&bot, dir.path(), 11, "agent", &picker, midnight, now).await;

            server.abort();
            let args: Vec<String> = serde_json::from_str(&std::fs::read_to_string(&got).expect("the CLI was run")).unwrap();
            let after = |flag: &str| args.iter().position(|a| a == flag).map(|i| args[i + 1].as_str());
            assert_eq!((after("--model"), after("--effort")), (Some(model), Some(effort)), "full read today: {full_read_today}; {args:?}");
        }
    }
}
