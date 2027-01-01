//! An agent proposing a recurring job on someone's behalf.
//!
//! The agent writes `[KAGE_JOB: <plain-language request>]` alone on a line.
//! On the interactive path kage strips it, keeps a pending proposal and posts
//! a card with ✅ / ❌ buttons. Only the person who asked, or the owner, can
//! press ✅, and kage then runs the ordinary `/job` flow as the person who
//! asked. Everywhere else (cron, hand-offs, review follow-ups) the marker is
//! stripped and nothing is kept: a recurring job needs someone present to
//! confirm it.
//!
//! The decisions are pure functions over a list so they can be tested without
//! Telegram; one process-wide store wraps them and persists every change.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// The marker's name, without brackets.
pub const MARKER: &str = "KAGE_JOB";

/// Most unanswered proposals one agent may have at a time.
pub const MAX_PENDING_PER_AGENT: usize = 3;

/// Longest request kept, in characters.
pub const MAX_BODY_CHARS: usize = 500;

/// How long a proposal waits for a press. Matches how long a permission
/// request card waits, so every confirmation card in the chat expires alike.
pub const PROPOSAL_TTL: Duration = Duration::hours(12);

/// How long an entry is remembered at all. Longer than [`PROPOSAL_TTL`] so a
/// press on a card that has timed out is answered "expired", not "unknown".
pub const PROPOSAL_KEEP: Duration = Duration::days(7);

/// Where a proposal stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Pending,
    Confirmed { by: String },
    Declined { by: String },
}

/// One proposal waiting for (or past) a press.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobProposal {
    pub id: String,
    /// The agent that proposed it.
    pub agent: String,
    /// The request, in the person's words.
    pub body: String,
    /// Role of the person whose turn it was, as it was then. Shown on the
    /// card only: permission is decided at confirm time from the role that
    /// user resolves to at that moment.
    pub proposer_role: String,
    /// Telegram user id of that person. Decides who may press: a role can be
    /// shared by several members, an id cannot. `None` (the asker could not
    /// be identified) leaves the card to the owner alone.
    #[serde(default)]
    pub proposer_user_id: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub status: Status,
}

/// Why a press did not go through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressRefusal {
    NotFound,
    AlreadyHandled,
    Expired,
}

impl PressRefusal {
    /// What the card is changed to.
    pub fn message(&self) -> &'static str {
        match self {
            Self::NotFound => "找不到這筆提議，請再說一次",
            Self::AlreadyHandled => "這筆已經處理過了",
            Self::Expired => "已逾時，請再說一次",
        }
    }
}

/// Pull `[KAGE_JOB: …]` lines out of a reply: cleaned text, the accepted
/// requests, and the reasons for any refused. Whole lines only; a mention in
/// the middle of a sentence is left alone.
pub fn extract_markers(text: &str) -> (String, Vec<String>, Vec<String>) {
    let open = format!("[{MARKER}:");
    let mut cleaned: Vec<&str> = Vec::new();
    let mut bodies: Vec<String> = Vec::new();
    let mut rejects = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if !(t.starts_with(&open) && t.ends_with(']')) {
            cleaned.push(line);
            continue;
        }
        let inner = t[open.len()..t.len() - 1].trim();
        if inner.is_empty() {
            rejects.push("內容是空的".to_string());
        } else if inner.chars().count() > MAX_BODY_CHARS {
            rejects.push(format!("內容超過 {MAX_BODY_CHARS} 字"));
        } else if !bodies.is_empty() {
            rejects.push("一則回覆最多提一個".to_string());
        } else {
            bodies.push(inner.to_string());
        }
    }
    while cleaned.last().is_some_and(|l| l.trim().is_empty()) {
        cleaned.pop();
    }
    (cleaned.join("\n"), bodies, rejects)
}

fn expired(p: &JobProposal, now: DateTime<Utc>) -> bool {
    now - p.created_at >= PROPOSAL_TTL
}

fn new_id(now: DateTime<Utc>) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!("{:x}{:x}", now.timestamp_millis(), SEQ.fetch_add(1, Ordering::Relaxed) % 256)
}

/// Keep what `agent` proposed for `proposer_role`. Entries older than
/// [`PROPOSAL_KEEP`] are dropped first; expired ones do not count towards the
/// per-agent cap. Returns the new
/// proposals and the reasons for any refused.
pub fn register_in(
    list: &mut Vec<JobProposal>,
    agent: &str,
    proposer_role: &str,
    proposer_user_id: Option<i64>,
    bodies: Vec<String>,
    now: DateTime<Utc>,
) -> (Vec<JobProposal>, Vec<String>) {
    list.retain(|p| now - p.created_at < PROPOSAL_KEEP);
    let mut made = Vec::new();
    let mut rejects = Vec::new();
    for body in bodies {
        let pending = list
            .iter()
            .filter(|p| p.agent == agent && p.status == Status::Pending && !expired(p, now))
            .count();
        if pending >= MAX_PENDING_PER_AGENT {
            rejects.push(format!(
                "還有 {MAX_PENDING_PER_AGENT} 個定期任務提議等著確認，請先處理那些卡片"
            ));
            continue;
        }
        let p = JobProposal {
            id: new_id(now),
            agent: agent.to_string(),
            body,
            proposer_role: proposer_role.to_string(),
            proposer_user_id,
            created_at: now,
            status: Status::Pending,
        };
        list.push(p.clone());
        made.push(p);
    }
    (made, rejects)
}

/// Whether this presser may answer the card: the person it was proposed for
/// (the same Telegram user, not merely the same role), or the owner. When the
/// asker's id was not known, only the owner may.
pub fn may_press(p: &JobProposal, presser_user_id: Option<i64>, presser_is_owner: bool) -> bool {
    presser_is_owner || (p.proposer_user_id.is_some() && presser_user_id == p.proposer_user_id)
}

/// What pressing ✅ should do, decided before anything is consumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickGate {
    /// The presser is neither the proposer nor the owner.
    NotYours,
    /// The agent that proposed it is no longer loaded.
    AgentGone,
    /// The proposer's role no longer reaches that agent.
    RoleNotAllowed,
    /// Go ahead and take the proposal.
    Go,
}

/// The ✅ decision as a pure function. `proposer_verdict` is the ordinary
/// boundary check of the proposer's role against the proposing agent, or
/// `None` when that agent no longer exists. Anything but `Allowed` refuses,
/// so a role the agent must not share with is refused even if it is also
/// listed as allowed.
pub fn click_gate(
    p: &JobProposal,
    presser_user_id: Option<i64>,
    presser_is_owner: bool,
    proposer_verdict: Option<crate::router::boundary::BoundaryVerdict>,
) -> ClickGate {
    use crate::router::boundary::BoundaryVerdict;
    if !may_press(p, presser_user_id, presser_is_owner) {
        return ClickGate::NotYours;
    }
    match proposer_verdict {
        None => ClickGate::AgentGone,
        Some(BoundaryVerdict::Allowed) => ClickGate::Go,
        Some(_) => ClickGate::RoleNotAllowed,
    }
}

fn settle_in(
    list: &mut [JobProposal],
    id: &str,
    now: DateTime<Utc>,
    next: Status,
) -> Result<JobProposal, PressRefusal> {
    let p = list.iter_mut().find(|p| p.id == id).ok_or(PressRefusal::NotFound)?;
    if p.status != Status::Pending {
        return Err(PressRefusal::AlreadyHandled);
    }
    if expired(p, now) {
        return Err(PressRefusal::Expired);
    }
    p.status = next;
    Ok(p.clone())
}

/// Mark a pending proposal confirmed by `by`. Done before the job runs, so a
/// second press cannot run it again.
pub fn take_for_confirm_in(
    list: &mut [JobProposal],
    id: &str,
    by: &str,
    now: DateTime<Utc>,
) -> Result<JobProposal, PressRefusal> {
    settle_in(list, id, now, Status::Confirmed { by: by.to_string() })
}

/// Mark a pending proposal declined by `by`.
pub fn decline_in(
    list: &mut [JobProposal],
    id: &str,
    by: &str,
    now: DateTime<Utc>,
) -> Result<JobProposal, PressRefusal> {
    settle_in(list, id, now, Status::Declined { by: by.to_string() })
}

/// The ✅ / ❌ buttons' data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobProposalCallback {
    Confirm(String),
    Decline(String),
}

impl JobProposalCallback {
    /// Wire form, well under Telegram's 64 bytes.
    pub fn to_data(&self) -> String {
        match self {
            Self::Confirm(id) => format!("jp+:{id}"),
            Self::Decline(id) => format!("jp-:{id}"),
        }
    }

    /// Parse a button's data; anything else is `None`.
    pub fn from_data(data: &str) -> Option<Self> {
        if let Some(id) = data.strip_prefix("jp+:").filter(|s| !s.is_empty()) {
            return Some(Self::Confirm(id.to_string()));
        }
        data.strip_prefix("jp-:")
            .filter(|s| !s.is_empty())
            .map(|id| Self::Decline(id.to_string()))
    }
}

/// The card's text.
pub fn card_text(p: &JobProposal, proposer_display: &str) -> String {
    format!(
        "🗓 {} 提議設定定期任務：\n「{}」\n提出的人：{}\n按「✅ 設定」才會建立；12 小時內沒按就作廢。",
        p.agent, p.body, proposer_display
    )
}

/// The proposals and where they are saved. `path` is `None` until [`init`]
/// (and in tests), in which case nothing touches the disk.
struct Store {
    list: Vec<JobProposal>,
    path: Option<PathBuf>,
}

/// `<data_dir>/cron/job-proposals.json`.
pub fn store_path(data_dir: &Path) -> PathBuf {
    data_dir.join("cron").join("job-proposals.json")
}

/// Write the list beside its target and rename it into place.
pub fn save_to(path: &Path, list: &[JobProposal]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(list).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

/// Read a saved list; a missing or unreadable file is an empty list.
pub fn load_from(path: &Path) -> Vec<JobProposal> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

impl Store {
    fn persist(&self) {
        if let Some(path) = &self.path {
            if let Err(e) = save_to(path, &self.list) {
                tracing::warn!(target: "kage::job_proposal", "proposals not written: {e}");
            }
        }
    }
}

static STORE: Mutex<Store> = Mutex::new(Store { list: Vec::new(), path: None });

fn store() -> std::sync::MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(|p| p.into_inner())
}

/// Start keeping proposals under `data_dir`, reading back what was saved.
pub fn init(data_dir: &Path) {
    let path = store_path(data_dir);
    let mut s = store();
    s.list = load_from(&path);
    s.path = Some(path);
}

/// [`register_in`] on the process-wide list.
pub fn register(
    agent: &str,
    proposer_role: &str,
    proposer_user_id: Option<i64>,
    bodies: Vec<String>,
    now: DateTime<Utc>,
) -> (Vec<JobProposal>, Vec<String>) {
    let mut s = store();
    let out = register_in(&mut s.list, agent, proposer_role, proposer_user_id, bodies, now);
    s.persist();
    out
}

/// The proposal with this id, whatever its state.
pub fn peek(id: &str) -> Option<JobProposal> {
    store().list.iter().find(|p| p.id == id).cloned()
}

/// [`take_for_confirm_in`] on the process-wide list.
pub fn take_for_confirm(id: &str, by: &str, now: DateTime<Utc>) -> Result<JobProposal, PressRefusal> {
    let mut s = store();
    let out = take_for_confirm_in(&mut s.list, id, by, now);
    s.persist();
    out
}

/// [`decline_in`] on the process-wide list.
pub fn decline(id: &str, by: &str, now: DateTime<Utc>) -> Result<JobProposal, PressRefusal> {
    let mut s = store();
    let out = decline_in(&mut s.list, id, by, now);
    s.persist();
    out
}

/// Drop proposals whose cards will never be posted.
pub fn forget(ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let mut s = store();
    s.list.retain(|p| !ids.contains(&p.id));
    s.persist();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap().with_timezone(&Utc)
    }

    fn made(list: &mut Vec<JobProposal>, agent: &str, role: &str) -> JobProposal {
        let (m, r) = register_in(list, agent, role, Some(11), vec!["每天早上提醒我喝水".into()], t0());
        assert!(r.is_empty(), "{r:?}");
        m.into_iter().next().unwrap()
    }

    fn body_of(src: &'static str) -> &'static str {
        &src[..src.find("#[cfg(test)]").unwrap_or(src.len())]
    }

    fn fn_body<'a>(src: &'a str, sig: &str) -> &'a str {
        let f = &src[src.find(sig).unwrap_or_else(|| panic!("{sig} exists"))..];
        &f[..f[1..].find("\n}\n").map(|i| i + 1).unwrap_or(f.len())]
    }

    #[test]
    fn a_marker_alone_on_a_line_is_taken_out() {
        let (text, bodies, rejects) =
            extract_markers("好的。\n[KAGE_JOB: 每週一提醒我倒垃圾, 還有資源回收 [可選]]\n按確認才會設定。");
        assert_eq!(text, "好的。\n按確認才會設定。");
        assert_eq!(bodies, vec!["每週一提醒我倒垃圾, 還有資源回收 [可選]"]);
        assert!(rejects.is_empty());
    }

    #[test]
    fn a_mention_inside_a_sentence_is_left_alone() {
        let src = "你可以寫 [KAGE_JOB: x] 這樣的行";
        let (text, bodies, rejects) = extract_markers(src);
        assert_eq!(text, src);
        assert!(bodies.is_empty() && rejects.is_empty());
    }

    #[test]
    fn empty_too_long_and_second_markers_are_refused_with_a_reason() {
        let long = "字".repeat(MAX_BODY_CHARS + 1);
        let ok = "字".repeat(MAX_BODY_CHARS);
        let src = format!("[KAGE_JOB:   ]\n[KAGE_JOB: {long}]\n[KAGE_JOB: {ok}]\n[KAGE_JOB: 第二個]");
        let (text, bodies, rejects) = extract_markers(&src);
        assert_eq!(text, "");
        assert_eq!(bodies, vec![ok]);
        assert_eq!(rejects.len(), 3);
        assert!(rejects.iter().all(|r| !r.is_empty()));
    }

    #[test]
    fn the_fourth_pending_for_one_agent_is_refused_and_another_agent_is_not_affected() {
        let mut list = Vec::new();
        for _ in 0..MAX_PENDING_PER_AGENT {
            made(&mut list, "alpha", "member_a");
        }
        let (m, r) = register_in(&mut list, "alpha", "member_a", Some(11), vec!["x".into()], t0());
        assert!(m.is_empty());
        assert_eq!(r.len(), 1);
        let (m, r) = register_in(&mut list, "beta", "member_a", Some(11), vec!["x".into()], t0());
        assert_eq!((m.len(), r.len()), (1, 0));
    }

    #[test]
    fn expired_proposals_do_not_use_up_the_cap() {
        let mut list = Vec::new();
        for _ in 0..MAX_PENDING_PER_AGENT {
            made(&mut list, "alpha", "member_a");
        }
        let later = t0() + PROPOSAL_TTL;
        let (m, r) = register_in(&mut list, "alpha", "member_a", Some(11), vec!["x".into()], later);
        assert_eq!((m.len(), r.len()), (1, 0));
        assert_eq!(list.len(), MAX_PENDING_PER_AGENT + 1, "timed-out cards are still known");
    }

    #[test]
    fn a_timed_out_card_says_expired_until_it_is_forgotten() {
        let mut list = Vec::new();
        let old = made(&mut list, "alpha", "member_a");
        let later = t0() + PROPOSAL_TTL;
        register_in(&mut list, "alpha", "member_a", Some(11), vec!["x".into()], later);
        assert_eq!(
            take_for_confirm_in(&mut list, &old.id, "member_a", later),
            Err(PressRefusal::Expired),
            "registering something new must not turn a timed-out card into an unknown one"
        );
        let much_later = t0() + PROPOSAL_KEEP;
        register_in(&mut list, "alpha", "member_a", Some(11), vec!["y".into()], much_later);
        assert_eq!(
            take_for_confirm_in(&mut list, &old.id, "member_a", much_later),
            Err(PressRefusal::NotFound)
        );
    }

    #[test]
    fn answered_proposals_do_not_use_up_the_cap() {
        let mut list = Vec::new();
        for _ in 0..MAX_PENDING_PER_AGENT {
            let p = made(&mut list, "alpha", "member_a");
            decline_in(&mut list, &p.id, "member_a", t0()).unwrap();
        }
        let (m, _) = register_in(&mut list, "alpha", "member_a", Some(11), vec!["x".into()], t0());
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn who_may_press() {
        let mut list = Vec::new();
        let p = made(&mut list, "alpha", "member_a");
        assert!(may_press(&p, Some(11), false), "the proposer");
        assert!(may_press(&p, Some(1), true), "the owner");
        assert!(may_press(&p, None, true), "the owner, however resolved");
        assert!(!may_press(&p, Some(12), false), "another member, even one sharing the role");
        assert!(!may_press(&p, None, false), "unresolvable");
    }

    #[test]
    fn a_proposal_from_an_unidentified_asker_is_the_owners_alone() {
        let mut list = Vec::new();
        let (m, _) = register_in(&mut list, "alpha", "member_a", None, vec!["x".into()], t0());
        let p = &m[0];
        assert!(!may_press(p, None, false), "two unknowns are not the same person");
        assert!(!may_press(p, Some(11), false));
        assert!(may_press(p, None, true));
    }

    #[test]
    fn a_proposer_the_agent_no_longer_admits_cannot_confirm() {
        use crate::router::boundary::BoundaryVerdict;
        let mut list = Vec::new();
        let p = made(&mut list, "alpha", "member_a");
        assert_eq!(click_gate(&p, Some(11), false, Some(BoundaryVerdict::Allowed)), ClickGate::Go);
        assert_eq!(click_gate(&p, Some(11), false, Some(BoundaryVerdict::Denied)), ClickGate::RoleNotAllowed);
        assert_eq!(
            click_gate(&p, Some(11), false, Some(BoundaryVerdict::Forbidden)),
            ClickGate::RoleNotAllowed,
            "a role the agent must not share with is refused"
        );
        // The owner pressing does not lend the proposer the agent.
        assert_eq!(click_gate(&p, Some(1), true, Some(BoundaryVerdict::Denied)), ClickGate::RoleNotAllowed);
        assert_eq!(click_gate(&p, Some(11), false, None), ClickGate::AgentGone);
        assert_eq!(click_gate(&p, Some(12), false, Some(BoundaryVerdict::Allowed)), ClickGate::NotYours);
    }

    #[test]
    fn a_saved_proposal_without_an_asker_id_still_loads() {
        let old = r#"[{"id":"a1","agent":"alpha","body":"x","proposer_role":"member_a","created_at":"2026-01-01T00:00:00Z","status":"Pending"}]"#;
        let list: Vec<JobProposal> = serde_json::from_str(old).unwrap();
        assert_eq!(list[0].proposer_user_id, None);
    }

    #[test]
    fn a_confirm_just_inside_the_deadline_works_and_one_past_it_does_not() {
        let mut list = Vec::new();
        let p = made(&mut list, "alpha", "member_a");
        let edge = t0() + PROPOSAL_TTL - Duration::seconds(1);
        assert!(take_for_confirm_in(&mut list, &p.id, "member_a", edge).is_ok());
        let p2 = made(&mut list, "alpha", "member_a");
        let past = t0() + PROPOSAL_TTL;
        assert_eq!(take_for_confirm_in(&mut list, &p2.id, "member_a", past), Err(PressRefusal::Expired));
        assert_eq!(decline_in(&mut list, &p2.id, "member_a", past), Err(PressRefusal::Expired));
    }

    #[test]
    fn a_proposal_is_handled_once() {
        let mut list = Vec::new();
        let p = made(&mut list, "alpha", "member_a");
        let got = take_for_confirm_in(&mut list, &p.id, "member_a", t0()).unwrap();
        assert_eq!(got.status, Status::Confirmed { by: "member_a".into() });
        assert_eq!(take_for_confirm_in(&mut list, &p.id, "owner", t0()), Err(PressRefusal::AlreadyHandled));
        assert_eq!(decline_in(&mut list, &p.id, "owner", t0()), Err(PressRefusal::AlreadyHandled));
        let q = made(&mut list, "alpha", "member_a");
        decline_in(&mut list, &q.id, "member_a", t0()).unwrap();
        assert_eq!(take_for_confirm_in(&mut list, &q.id, "member_a", t0()), Err(PressRefusal::AlreadyHandled));
        assert_eq!(take_for_confirm_in(&mut list, "nope", "member_a", t0()), Err(PressRefusal::NotFound));
        for r in [PressRefusal::NotFound, PressRefusal::AlreadyHandled, PressRefusal::Expired] {
            assert!(!r.message().is_empty());
        }
    }

    #[test]
    fn each_refusal_tells_the_presser_what_happened() {
        let not_found = PressRefusal::NotFound.message();
        let handled = PressRefusal::AlreadyHandled.message();
        let expired = PressRefusal::Expired.message();
        assert!(not_found.contains("找不到"), "{not_found}");
        assert!(handled.contains("處理過"), "{handled}");
        assert!(expired.contains("逾時"), "{expired}");
    }

    #[test]
    fn button_data_round_trips_and_stays_short() {
        let mut list = Vec::new();
        let p = made(&mut list, "alpha", "member_a");
        for cb in [JobProposalCallback::Confirm(p.id.clone()), JobProposalCallback::Decline(p.id.clone())] {
            let data = cb.to_data();
            assert!(data.len() <= 64, "{data}");
            assert_eq!(JobProposalCallback::from_data(&data), Some(cb));
        }
        for other in ["cal+:abc", "jpl", "jp+:", "jp-:", "xfer:1", ""] {
            assert_eq!(JobProposalCallback::from_data(other), None, "{other}");
        }
    }

    #[test]
    fn ids_are_unique_within_one_instant() {
        let mut list = Vec::new();
        let (m, _) = register_in(&mut list, "alpha", "member_a", Some(11), vec!["a".into()], t0());
        let (n, _) = register_in(&mut list, "beta", "member_a", Some(11), vec!["a".into()], t0());
        assert_ne!(m[0].id, n[0].id);
    }

    #[test]
    fn the_card_names_the_agent_the_request_and_the_proposer() {
        let mut list = Vec::new();
        let p = made(&mut list, "alpha", "member_a");
        let text = card_text(&p, "Member A");
        assert!(text.contains("alpha") && text.contains(&p.body) && text.contains("Member A"));
        assert!(text.contains("✅ 設定") && text.contains("12 小時"));
    }

    #[test]
    fn saved_proposals_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        assert!(load_from(&path).is_empty(), "no file yet");
        let mut list = Vec::new();
        made(&mut list, "alpha", "member_a");
        let p = made(&mut list, "beta", "member_b");
        take_for_confirm_in(&mut list, &p.id, "member_b", t0()).unwrap();
        save_to(&path, &list).unwrap();
        assert!(path.exists());
        assert!(!path.with_extension("json.tmp").exists());
        assert_eq!(load_from(&path), list);
        std::fs::write(&path, "not json").unwrap();
        assert!(load_from(&path).is_empty(), "a damaged file is an empty list");
    }

    /// The process-wide list, through the functions the bot calls. This is the
    /// only test that points it at a file; it is detached again on the way out.
    #[test]
    fn the_shared_list_is_saved_on_every_change_and_read_back_at_start() {
        struct Detach;
        impl Drop for Detach {
            fn drop(&mut self) {
                store().path = None;
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        let now = Utc::now();
        let mut earlier = Vec::new();
        let (mut left, _) =
            register_in(&mut earlier, "store-agent", "member_a", Some(11), vec!["先前留下的".into()], now);
        let kept = left.remove(0);
        save_to(&path, &earlier).unwrap();

        let _detach = Detach;
        init(dir.path());
        assert_eq!(peek(&kept.id), Some(kept.clone()), "what was saved is there again after a start");

        let (made, rejects) =
            register("store-agent", "member_a", Some(11), vec!["每天早上提醒我喝水".into()], now);
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(made.len(), 1, "the proposal comes back to the caller for its card");
        let a = made[0].clone();
        assert_eq!(
            (a.agent.as_str(), a.body.as_str(), a.proposer_role.as_str(), a.proposer_user_id),
            ("store-agent", "每天早上提醒我喝水", "member_a", Some(11))
        );
        assert_eq!(peek(&a.id), Some(a.clone()), "a press can find it");
        assert!(load_from(&path).contains(&a), "registering writes the file");

        take_for_confirm(&a.id, "member_a", now).unwrap();
        assert!(
            load_from(&path)
                .iter()
                .any(|p| p.id == a.id && p.status == Status::Confirmed { by: "member_a".into() }),
            "confirming writes the file"
        );
        decline(&kept.id, "owner", now).unwrap();
        assert!(
            load_from(&path)
                .iter()
                .any(|p| p.id == kept.id && p.status == Status::Declined { by: "owner".into() }),
            "declining writes the file"
        );

        forget(std::slice::from_ref(&a.id));
        assert_eq!(peek(&a.id), None, "a forgotten proposal is gone");
        assert!(peek(&kept.id).is_some(), "and only that one");
        let saved = load_from(&path);
        assert!(
            !saved.iter().any(|p| p.id == a.id) && saved.iter().any(|p| p.id == kept.id),
            "forgetting writes the file"
        );
        forget(std::slice::from_ref(&kept.id));
    }

    #[test]
    fn the_interactive_path_strips_registers_and_does_it_before_the_shared_processor() {
        let pipeline = body_of(include_str!("pipeline.rs"));
        let strip = pipeline
            .find(&format!("job_proposal::{}(&response.text", "extract_markers"))
            .expect("markers stripped");
        let reg = pipeline
            .find(&format!("job_proposal::{}(&target.handle.name, &role_name, msg.user_id", "register"))
            .expect("proposals kept for the asker's role");
        let process = pipeline
            .find(&["agent_reply::process(", "\n        &response.text"].concat())
            .expect("shared processor");
        assert!(strip < reg && reg < process, "the interactive turn takes the marker before process() would drop it");
        assert!(pipeline.contains(&format!("job_proposal::{}(", "forget")), "stopped turns leave no card-less proposal");
    }

    #[test]
    fn the_non_interactive_processor_strips_and_never_registers() {
        let reply = body_of(include_str!("agent_reply.rs"));
        assert!(reply.contains(&format!("job_proposal::{}(", "extract_markers")), "stripped there");
        assert!(!reply.contains(&format!("job_proposal::{}(", "register")), "but never kept");
    }

    #[test]
    fn the_runner_posts_a_card_wherever_it_posts_calendar_proposals() {
        let runner = body_of(include_str!("teloxide_runner.rs"));
        let cal = runner.matches(&format!("{}(", "send_calendar_proposals")).count();
        let job = runner.matches(&format!("{}(", "send_job_proposals")).count();
        assert!(job >= 2, "the card sender exists and is used");
        assert_eq!(cal, job, "every place that posts calendar buttons posts job cards too");
    }

    #[test]
    fn confirming_runs_the_same_function_as_the_job_command() {
        let runner = body_of(include_str!("teloxide_runner.rs"));
        let call = format!("{}(", "run_job_turn");
        let click = fn_body(runner, "async fn handle_job_proposal_click(");
        assert!(click.contains(&call), "the button runs the shared /job flow");
        let cmd = fn_body(runner, "async fn handle_job_command(");
        assert!(cmd.contains(&call), "/job itself runs it");
        assert!(
            click.contains(&format!("jp::{}(", "take_for_confirm"))
                && click.find(&format!("jp::{}(", "take_for_confirm")) < click.find(&call),
            "the proposal is marked handled before the job runs"
        );
        assert!(
            click.contains(&format!("jp::{}(", "click_gate")),
            "the press goes through the gate"
        );
        assert!(
            click.contains(&format!("boundary::{}(a, role)", "check_role")),
            "the proposer is checked with the ordinary boundary check, not a private rule"
        );
        assert!(
            click.contains(&format!("{}(chat_id, p.proposer_user_id, &services.roles)", "resolve_role")),
            "the proposer's role is resolved again at confirm time"
        );
        assert!(
            !click.contains(&format!("p.{}.clone()", "proposer_role"))
                && !click.contains(&format!("&p.{}", "proposer_role")),
            "the saved role is never used to decide or to run"
        );
        assert!(
            click.contains("q.from.id.0 as i64") && !click.contains(&format!("{}(&p, presser_role", "click_gate")),
            "the presser is identified by user id, not by role"
        );
    }

    #[test]
    fn the_callback_router_reaches_the_job_card_handler() {
        let runner = body_of(include_str!("teloxide_runner.rs"));
        let route = runner
            .find(&format!("JobProposalCallback::{}(data)", "from_data"))
            .expect("presses routed");
        let handler = fn_body(runner, "async fn handle_callback_query(");
        assert!(handler.contains(&format!("JobProposalCallback::{}(data)", "from_data")));
        assert!(runner[route..].contains(&format!("{}(", "handle_job_proposal_click")));
        let wall = runner.find("// Owner-only gate for the admin callbacks below").expect("owner wall");
        assert!(route < wall, "any registered member may answer, so before the owner-only wall");
    }

    /// The button handler needs a live Telegram client, so these two are held
    /// at the source: who is turned away before anything is settled, and which
    /// thread the confirmed job runs in.
    #[test]
    fn a_press_by_someone_else_is_turned_away_before_the_card_is_settled() {
        let runner = body_of(include_str!("teloxide_runner.rs"));
        let click = fn_body(runner, "async fn handle_job_proposal_click(");
        let refuse = click
            .find(&format!("if gate == ClickGate::{} {{", "NotYours"))
            .expect("a press that is neither the asker's nor the owner's is refused");
        let stop = refuse + click[refuse..].find("return;").expect("and the handler stops there");
        assert!(click[refuse..stop].contains("只有提出的人或主人可以按"), "the presser is told why");
        for settle in ["decline", "take_for_confirm"] {
            let at = click.find(&format!("jp::{settle}(")).expect("the card is settled further down");
            assert!(stop < at, "turned away before jp::{settle} can settle the card");
        }
    }

    #[test]
    fn a_confirmed_job_runs_in_the_agents_own_thread_when_it_has_one() {
        let runner = body_of(include_str!("teloxide_runner.rs"));
        let click = fn_body(runner, "async fn handle_job_proposal_click(");
        let flat = click.split_whitespace().collect::<Vec<_>>().join(" ");
        let pick = [
            "let thread = if agent.thread_id <= 0 || agent.thread_id > i32::MAX as i64 ",
            "{ m.thread_id } else { Some(agent.thread_id as i32) };",
        ]
        .concat();
        let at = flat.find(&pick).expect("no usable thread id falls back to the card's thread; otherwise the agent's own");
        let run = flat.find(&format!("{}(", "run_job_turn")).expect("the shared /job flow");
        assert!(at < run && flat[run..].contains("thread,"), "and that thread is the one the job is run in");
    }
}
