//! A pull request merged by a button the owner presses.
//!
//! An agent may not merge on its own ([`crate::bot::merge_lock`]). One that
//! has a pull request ready writes `[KAGE_MERGE: pr=<number>, repo=<owner/name>]`
//! alone on a line. In a turn where the owner is asking, kage strips the
//! line, looks the pull request up and posts a card with ✅ / ❌. Only the
//! owner's press counts. kage then runs the merge itself, as a merge commit, pinned
//! to the commit the card was made for. Everywhere else (cron, hand-offs,
//! review follow-ups) the marker is stripped and nothing is kept.
//!
//! What may be merged this way is narrow on purpose:
//!
//! - only repositories listed in `merge_requests.repos` of `config.yaml`; the
//!   list is empty by default, which turns the whole feature off;
//! - only an open, non-draft pull request into [`TARGET_BRANCH`];
//! - only the commit that was its head when the card was posted: a push
//!   after that voids the card.
//!
//! The decisions are pure functions over a list so they can be tested without
//! Telegram or GitHub; one process-wide store wraps them and persists every
//! change. [`run_gh`] is the only place in kage that starts `gh`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// The marker's name, without brackets.
pub const MARKER: &str = "KAGE_MERGE";

/// The one branch a pull request may be merged into from a card. A release
/// pull request into `main` does not go through this button.
pub const TARGET_BRANCH: &str = "develop";

/// Most unanswered cards one agent may have at a time.
pub const MAX_PENDING_PER_AGENT: usize = 3;

/// How long a card waits for a press. Matches the other confirmation cards.
pub const REQUEST_TTL: Duration = Duration::hours(12);

/// How long an entry is remembered at all. Longer than [`REQUEST_TTL`] so a
/// press on a card that has timed out is answered "expired", not "unknown".
pub const REQUEST_KEEP: Duration = Duration::days(7);

/// How long one `gh` call may take before it is stopped.
const GH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// `merge_requests` in `config.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Repositories (`owner/name`) whose pull requests may be merged from a
    /// card. Empty = the feature is off and no card is ever posted.
    #[serde(default)]
    pub repos: Vec<String>,
}

/// What one marker asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    /// The pull request's number.
    pub pr: u64,
    /// `None` when the marker names no repository.
    pub repo: Option<String>,
}

/// Whether `repo` is written `owner/name` with the characters GitHub allows.
/// It is handed to `gh` as an argument, so nothing that could read as an
/// option or a path is let through.
pub fn valid_repo(repo: &str) -> bool {
    let ok = |part: &str| {
        !part.is_empty()
            && !part.starts_with(['-', '.'])
            && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    match repo.split_once('/') {
        Some((owner, name)) => ok(owner) && ok(name),
        None => false,
    }
}

fn parse_ask(inner: &str) -> Result<Ask, String> {
    let mut pr = None;
    let mut repo = None;
    for field in inner.split(',') {
        let Some((key, value)) = field.split_once('=') else {
            return Err(format!("看不懂「{}」，寫法是 pr=<號>, repo=<owner/name>", field.trim()));
        };
        let value = value.trim();
        match key.trim() {
            "pr" => match value.trim_start_matches('#').parse::<u64>() {
                Ok(n) if n > 0 => pr = Some(n),
                _ => return Err(format!("pr= 後面要是 PR 號碼，不是「{value}」")),
            },
            "repo" => {
                if !valid_repo(value) {
                    return Err(format!("repo= 後面要是 owner/name，不是「{value}」"));
                }
                repo = Some(value.to_string());
            }
            other => return Err(format!("沒有「{other}」這個欄位，只有 pr 與 repo")),
        }
    }
    match pr {
        Some(pr) => Ok(Ask { pr, repo }),
        None => Err("沒有寫 pr=<號>".to_string()),
    }
}

/// Pull `[KAGE_MERGE: …]` lines out of a reply: cleaned text, the requests
/// that could be read, and the reasons for any that could not. Whole lines
/// only; a mention in the middle of a sentence is left alone.
pub fn extract_markers(text: &str) -> (String, Vec<Ask>, Vec<String>) {
    let open = format!("[{MARKER}:");
    let mut cleaned: Vec<&str> = Vec::new();
    let mut asks: Vec<Ask> = Vec::new();
    let mut rejects = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if !(t.starts_with(&open) && t.ends_with(']')) {
            cleaned.push(line);
            continue;
        }
        match parse_ask(t[open.len()..t.len() - 1].trim()) {
            Err(why) => rejects.push(why),
            Ok(_) if !asks.is_empty() => rejects.push("一則回覆最多請求合併一支".to_string()),
            Ok(ask) => asks.push(ask),
        }
    }
    while cleaned.last().is_some_and(|l| l.trim().is_empty()) {
        cleaned.pop();
    }
    (cleaned.join("\n"), asks, rejects)
}

/// Which listed repository a request is for, or why none.
///
/// A request must name a listed repository. When exactly one is listed the
/// name may be left out. The spelling returned is the list's own.
pub fn resolve_repo(allowed: &[String], asked: Option<&str>) -> Result<String, String> {
    if allowed.is_empty() {
        return Err("這個部署沒有開放用確認鈕合併（config.yaml 的 merge_requests.repos 是空的），請直接回報 owner".to_string());
    }
    match asked {
        Some(repo) => allowed
            .iter()
            .find(|a| a.eq_ignore_ascii_case(repo))
            .cloned()
            .ok_or_else(|| format!("{repo} 不在可以用確認鈕合併的清單裡")),
        None if allowed.len() == 1 => Ok(allowed[0].clone()),
        None => Err("可以合併的倉不只一個，要寫 repo=<owner/name>".to_string()),
    }
}

/// What GitHub says about a pull request, as `gh pr view --json` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PrFacts {
    /// Its number.
    pub number: u64,
    /// Its title.
    #[serde(default)]
    pub title: String,
    /// `OPEN`, `CLOSED` or `MERGED`.
    pub state: String,
    /// The branch it would be merged into.
    #[serde(rename = "baseRefName")]
    pub base: String,
    /// The branch it comes from.
    #[serde(rename = "headRefName", default)]
    pub branch: String,
    /// The commit at the tip of that branch.
    #[serde(rename = "headRefOid")]
    pub head: String,
    /// Whether it is still a draft.
    #[serde(rename = "isDraft", default)]
    pub draft: bool,
    /// Its page.
    #[serde(default)]
    pub url: String,
}

/// The fields [`PrFacts`] is read from.
const VIEW_FIELDS: &str = "number,title,state,baseRefName,headRefName,headRefOid,isDraft,url";

/// Arguments of the `gh` call that reads a pull request.
pub fn view_args(repo: &str, pr: u64) -> Vec<String> {
    ["pr", "view", &pr.to_string(), "--repo", repo, "--json", VIEW_FIELDS]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// Read `gh pr view --json` output.
pub fn parse_facts(json: &str) -> Option<PrFacts> {
    serde_json::from_str(json).ok()
}

/// Whether `head` is a full commit id. Only such a value is ever handed to
/// `--match-head-commit`.
fn is_commit_id(head: &str) -> bool {
    head.len() >= 40 && head.chars().all(|c| c.is_ascii_hexdigit())
}

/// Whether GitHub shows the pull request as merged.
fn is_merged(f: &PrFacts) -> bool {
    f.state.eq_ignore_ascii_case("merged")
}

/// Why a pull request cannot be merged from a card, if it cannot.
pub fn not_mergeable_reason(asked_pr: u64, f: &PrFacts) -> Option<String> {
    if f.number != asked_pr {
        return Some(format!("查到的是 #{}，不是 #{asked_pr}", f.number));
    }
    if !f.state.eq_ignore_ascii_case("open") {
        return Some(format!("#{asked_pr} 不是開著的（{}）", f.state));
    }
    if f.base != TARGET_BRANCH {
        return Some(format!("#{asked_pr} 是開到 {} 的，確認鈕只合併開到 {TARGET_BRANCH} 的 PR", f.base));
    }
    if f.draft {
        return Some(format!("#{asked_pr} 還是草稿"));
    }
    if !is_commit_id(&f.head) {
        return Some(format!("#{asked_pr} 查不到最新提交"));
    }
    None
}

/// Where a request stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    /// The card is waiting for the owner.
    Pending,
    /// The owner pressed ✅; the merge is running or its result was lost.
    Confirmed {
        /// Who pressed.
        by: String,
    },
    /// The owner pressed ❌.
    Declined {
        /// Who pressed.
        by: String,
    },
    /// kage merged it.
    Merged {
        /// Who pressed.
        by: String,
    },
    /// The merge was tried and did not go through.
    Failed {
        /// Who pressed.
        by: String,
        /// What went wrong.
        why: String,
    },
    /// The merge was sent, and GitHub does not show the pull request as
    /// merged (it may be queued behind checks) or could not be asked.
    Unknown {
        /// Who pressed.
        by: String,
        /// What is known.
        why: String,
    },
    /// The card no longer stands for the pull request as it is now.
    Void {
        /// What changed.
        why: String,
    },
}

/// One request waiting for (or past) a press.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeRequest {
    /// The id carried by the card's buttons.
    pub id: String,
    /// The agent that asked.
    pub agent: String,
    /// `owner/name`, in the spelling of the configured list.
    pub repo: String,
    /// The pull request's number.
    pub pr: u64,
    /// Its title, for the card.
    pub title: String,
    /// The pull request's branch, for the card.
    pub branch: String,
    /// The commit the card was made for. The merge is pinned to it.
    pub head: String,
    /// Its page, for the card.
    pub url: String,
    /// Role of the person whose turn it was. Shown on the card only: who may
    /// press is decided from the presser, at the press.
    pub asker_role: String,
    /// Telegram user id of that person, when known.
    #[serde(default)]
    pub asker_user_id: Option<i64>,
    /// When the request was kept; the card expires [`REQUEST_TTL`] later.
    pub created_at: DateTime<Utc>,
    /// Whether its card has reached the chat ([`posted_in`]). A request
    /// whose card never did cannot be answered, and takes no place among
    /// the cards an agent may have waiting.
    #[serde(default)]
    pub posted: bool,
    /// Where it stands.
    pub status: Status,
}

/// Arguments of the one `gh` call that merges. Always a merge commit, always
/// pinned to the commit the card was made for; the agent chooses neither.
pub fn merge_args(r: &MergeRequest) -> Vec<String> {
    ["pr", "merge", &r.pr.to_string(), "--repo", &r.repo, "--merge", "--match-head-commit", &r.head]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// Why a press did not go through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressRefusal {
    /// No request has this id.
    NotFound,
    /// It was pressed, voided or concluded before.
    AlreadyHandled,
    /// It waited longer than [`REQUEST_TTL`].
    Expired,
}

impl PressRefusal {
    /// What the card is changed to.
    pub fn message(&self) -> &'static str {
        match self {
            Self::NotFound => "找不到這筆合併請求，請再提一次",
            Self::AlreadyHandled => "這筆已經處理過了",
            Self::Expired => "已逾時，沒有合併；需要的話請再提一次",
        }
    }
}

/// What a card is changed to when it is pressed after it was settled, or
/// `None` to leave the card alone. A confirmed request is being merged right
/// now, or its result is already on the card: a second tap must not replace
/// either with a bare "already handled".
pub fn settled_text(r: &MergeRequest) -> Option<String> {
    let label = format!("{}#{}", r.repo, r.pr);
    match &r.status {
        Status::Pending | Status::Confirmed { .. } => None,
        Status::Declined { by } => Some(format!("❌ {by} 決定不合併 {label}")),
        Status::Merged { by } => Some(format!("✅ {by} 按了合併，{label} 已合併進 {TARGET_BRANCH}")),
        Status::Failed { why, .. } => Some(format!("⚠ {label} 沒有合併成功：{why}")),
        Status::Unknown { why, .. } => Some(format!("❓ {label} 有沒有合併要到 PR 頁面確認：{why}")),
        Status::Void { why } => Some(format!("🚫 沒有合併 {label}：{why}")),
    }
}

fn expired(r: &MergeRequest, now: DateTime<Utc>) -> bool {
    now - r.created_at >= REQUEST_TTL
}

fn new_id(now: DateTime<Utc>) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!("{:x}{:x}", now.timestamp_millis(), SEQ.fetch_add(1, Ordering::Relaxed) % 256)
}

/// Who asked, for a request being kept.
#[derive(Debug, Clone, Copy)]
pub struct Asker<'a> {
    /// The agent that wrote the marker.
    pub agent: &'a str,
    /// Role of the person whose turn it is.
    pub role: &'a str,
    /// Telegram user id of that person, when known.
    pub user_id: Option<i64>,
}

/// Keep a request for a pull request already found mergeable. Entries older
/// than [`REQUEST_KEEP`] are dropped first.
///
/// Asking again for the same pull request always gives a fresh card. The
/// card before it is left as it is here: it is the only one in the chat
/// until the new one has been posted, and is voided then ([`posted_in`]).
/// A card for an older commit cannot merge in the meantime: the commit is
/// compared again at the press ([`still_stands`]).
pub fn register_in(
    list: &mut Vec<MergeRequest>,
    asker: Asker<'_>,
    repo: &str,
    facts: &PrFacts,
    now: DateTime<Utc>,
) -> Result<MergeRequest, String> {
    list.retain(|r| now - r.created_at < REQUEST_KEEP);
    let waiting = |r: &MergeRequest| r.status == Status::Pending && !expired(r, now);
    let same = |r: &MergeRequest| r.repo == repo && r.pr == facts.number;
    // Counted: cards that are in the chat. The ones this card will replace
    // once it is posted are not, and neither is a request whose card never
    // got there (the reply it belonged to could not be sent): nobody can
    // press it, so it must not stand in the way of the next one.
    let pending =
        list.iter().filter(|r| r.agent == asker.agent && waiting(r) && r.posted && !same(r)).count();
    if pending >= MAX_PENDING_PER_AGENT {
        return Err(format!("還有 {MAX_PENDING_PER_AGENT} 張合併確認卡等著按，請先處理那些卡片"));
    }
    let r = MergeRequest {
        id: new_id(now),
        agent: asker.agent.to_string(),
        repo: repo.to_string(),
        pr: facts.number,
        title: facts.title.clone(),
        branch: facts.branch.clone(),
        head: facts.head.clone(),
        url: facts.url.clone(),
        asker_role: asker.role.to_string(),
        asker_user_id: asker.user_id,
        created_at: now,
        posted: false,
        status: Status::Pending,
    };
    list.push(r.clone());
    Ok(r)
}

/// The card of request `id` has reached the chat: every card kept before it
/// that still waits for the same pull request is voided, so one pull request
/// ends with one card that can be pressed — the one asked for last. A card
/// kept after it is left alone: when two are kept before either is posted,
/// whichever is posted first must not void the other only to be voided by
/// it. Nothing changes when `id` is not kept (the request was dropped with
/// its turn).
pub fn posted_in(list: &mut [MergeRequest], id: &str) {
    let Some(at) = list.iter().position(|r| r.id == id) else {
        return;
    };
    let (earlier, rest) = list.split_at_mut(at);
    let this = &mut rest[0];
    this.posted = true;
    for r in earlier {
        if r.repo == this.repo && r.pr == this.pr && r.status == Status::Pending {
            r.status = Status::Void { why: "同一支 PR 有了新的確認卡".to_string() };
        }
    }
}

/// Whether this presser may answer a card. Only the owner: the person who
/// asked, and the agent, cannot stand in.
pub fn may_press(presser_is_owner: bool) -> bool {
    presser_is_owner
}

/// Whether a request written in this person's turn is kept. Only in the
/// owner's turn: kage reads the pull request with its own login and shows
/// its title, branch and link on the card, and the card goes to the chat the
/// turn is in. In anyone else's turn that would show them a repository they
/// may not be able to read, in a chat where the one person who may press
/// may not be — and it would void the owner's own card for the same pull
/// request.
pub fn may_ask(asker_is_owner: bool) -> bool {
    asker_is_owner
}

/// Why a request in someone else's turn was not kept.
pub const NOT_THE_OWNERS_TURN: &str = "只有 owner 當場在問的回合才能提出合併確認卡，請直接回報 owner";

fn settle_in(
    list: &mut [MergeRequest],
    id: &str,
    now: DateTime<Utc>,
    next: Status,
) -> Result<MergeRequest, PressRefusal> {
    let r = list.iter_mut().find(|r| r.id == id).ok_or(PressRefusal::NotFound)?;
    if r.status != Status::Pending {
        return Err(PressRefusal::AlreadyHandled);
    }
    if expired(r, now) {
        return Err(PressRefusal::Expired);
    }
    r.status = next;
    Ok(r.clone())
}

/// Mark a waiting request confirmed by `by`. Done before the merge runs, so
/// a second press cannot run it again.
pub fn take_for_confirm_in(
    list: &mut [MergeRequest],
    id: &str,
    by: &str,
    now: DateTime<Utc>,
) -> Result<MergeRequest, PressRefusal> {
    settle_in(list, id, now, Status::Confirmed { by: by.to_string() })
}

/// Mark a waiting request declined by `by`.
pub fn decline_in(
    list: &mut [MergeRequest],
    id: &str,
    by: &str,
    now: DateTime<Utc>,
) -> Result<MergeRequest, PressRefusal> {
    settle_in(list, id, now, Status::Declined { by: by.to_string() })
}

/// Record how a confirmed request ended. Only a confirmed one changes.
pub fn conclude_in(list: &mut [MergeRequest], id: &str, outcome: Status) {
    if let Some(r) = list.iter_mut().find(|r| r.id == id) {
        if matches!(r.status, Status::Confirmed { .. }) {
            r.status = outcome;
        }
    }
}

/// At the press: whether the pull request is still the one the card was made
/// for. `Err` carries why the card is void; nothing is merged then.
pub fn still_stands(r: &MergeRequest, now_facts: &PrFacts) -> Result<(), String> {
    if let Some(why) = not_mergeable_reason(r.pr, now_facts) {
        return Err(why);
    }
    if now_facts.head != r.head {
        return Err(format!(
            "#{} 在這張卡之後有新的提交（{} → {}），這張卡作廢",
            r.pr,
            short(&r.head),
            short(&now_facts.head)
        ));
    }
    Ok(())
}

/// The first characters of a commit id, for people.
pub fn short(head: &str) -> &str {
    head.get(..7).unwrap_or(head)
}

/// The ✅ / ❌ buttons' data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeRequestCallback {
    /// ✅ with the request's id.
    Confirm(String),
    /// ❌ with the request's id.
    Decline(String),
}

impl MergeRequestCallback {
    /// Wire form, well under Telegram's 64 bytes.
    pub fn to_data(&self) -> String {
        match self {
            Self::Confirm(id) => format!("mr+:{id}"),
            Self::Decline(id) => format!("mr-:{id}"),
        }
    }

    /// Parse a button's data; anything else is `None`.
    pub fn from_data(data: &str) -> Option<Self> {
        if let Some(id) = data.strip_prefix("mr+:").filter(|s| !s.is_empty()) {
            return Some(Self::Confirm(id.to_string()));
        }
        data.strip_prefix("mr-:")
            .filter(|s| !s.is_empty())
            .map(|id| Self::Decline(id.to_string()))
    }
}

/// The card's text.
pub fn card_text(r: &MergeRequest, asker_display: &str) -> String {
    format!(
        "🔀 {} 請求合併 {}#{}\n「{}」\n{} → {TARGET_BRANCH}，提交 {}\n{}\n提出時在問的人：{}\n只有 owner 按「✅ 合併」才會合併，由 kage 執行；12 小時內沒按、或 PR 有新的提交，這張卡就作廢。",
        r.agent,
        r.repo,
        r.pr,
        r.title,
        r.branch,
        short(&r.head),
        r.url,
        asker_display
    )
}

/// The requests, where they are saved, and what may be merged. `path` is
/// `None` until [`init`] (and in tests), in which case nothing touches the
/// disk; `allowed` is empty until then, which keeps the feature off.
struct Store {
    list: Vec<MergeRequest>,
    path: Option<PathBuf>,
    allowed: Vec<String>,
}

/// `<data_dir>/cron/merge-requests.json`.
pub fn store_path(data_dir: &Path) -> PathBuf {
    data_dir.join("cron").join("merge-requests.json")
}

/// Write the list beside its target and rename it into place.
pub fn save_to(path: &Path, list: &[MergeRequest]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(list).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

/// Read a saved list; a missing or unreadable file is an empty list.
pub fn load_from(path: &Path) -> Vec<MergeRequest> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

impl Store {
    fn persist(&self) {
        if let Some(path) = &self.path {
            if let Err(e) = save_to(path, &self.list) {
                tracing::warn!(target: "kage::merge_request", "merge requests not written: {e}");
            }
        }
    }
}

static STORE: Mutex<Store> = Mutex::new(Store { list: Vec::new(), path: None, allowed: Vec::new() });

fn store() -> std::sync::MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(|p| p.into_inner())
}

/// Start keeping requests under `data_dir`, reading back what was saved, and
/// take the list of repositories that may be merged from a card. Entries
/// that are not `owner/name` are left out, and said so in the log.
pub fn init(data_dir: &Path, settings: &Settings) {
    let path = store_path(data_dir);
    let allowed: Vec<String> = settings
        .repos
        .iter()
        .map(|r| r.trim().to_string())
        .filter(|r| {
            let ok = valid_repo(r);
            if !ok {
                tracing::warn!(target: "kage::merge_request", repo = %r, "merge_requests.repos entry is not owner/name — left out");
            }
            ok
        })
        .collect();
    let mut s = store();
    s.list = load_from(&path);
    s.path = Some(path);
    s.allowed = allowed;
}

/// The repositories that may be merged from a card in this process.
pub fn allowed_repos() -> Vec<String> {
    store().allowed.clone()
}

/// The request with this id, whatever its state.
pub fn peek(id: &str) -> Option<MergeRequest> {
    store().list.iter().find(|r| r.id == id).cloned()
}

/// [`take_for_confirm_in`] on the process-wide list.
pub fn take_for_confirm(id: &str, by: &str, now: DateTime<Utc>) -> Result<MergeRequest, PressRefusal> {
    let mut s = store();
    let out = take_for_confirm_in(&mut s.list, id, by, now);
    s.persist();
    out
}

/// [`decline_in`] on the process-wide list.
pub fn decline(id: &str, by: &str, now: DateTime<Utc>) -> Result<MergeRequest, PressRefusal> {
    let mut s = store();
    let out = decline_in(&mut s.list, id, by, now);
    s.persist();
    out
}

/// [`conclude_in`] on the process-wide list.
pub fn conclude(id: &str, outcome: Status) {
    let mut s = store();
    conclude_in(&mut s.list, id, outcome);
    s.persist();
}

/// What the card is changed to for a press that did not go through, or
/// `None` to leave it as it is (see [`settled_text`]).
pub fn refusal_text(id: &str, refusal: PressRefusal) -> Option<String> {
    match refusal {
        PressRefusal::AlreadyHandled => peek(id).and_then(|r| settled_text(&r)),
        PressRefusal::NotFound | PressRefusal::Expired => Some(refusal.message().to_string()),
    }
}

/// [`posted_in`] on the process-wide list. Called once the card is in the
/// chat, never before: a card that could not be posted voids nothing.
pub fn posted(id: &str) {
    let mut s = store();
    posted_in(&mut s.list, id);
    s.persist();
}

/// Drop requests whose cards will never be posted.
pub fn forget(ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let mut s = store();
    s.list.retain(|r| !ids.contains(&r.id));
    s.persist();
}

/// Run `gh` with `args` and return what it printed. The only place kage
/// starts `gh`; it is given arguments, never a shell line.
pub async fn run_gh(args: &[String]) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new("gh");
    cmd.args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let out = match tokio::time::timeout(GH_TIMEOUT, cmd.output()).await {
        Err(_) => return Err(format!("gh 超過 {} 秒沒有回應", GH_TIMEOUT.as_secs())),
        Ok(Err(e)) => return Err(format!("gh 沒能啟動：{e}")),
        Ok(Ok(out)) => out,
    };
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let err: String = err.trim().chars().take(300).collect();
    Err(if err.is_empty() { format!("gh 結束代碼 {}", out.status) } else { err })
}

/// Ask GitHub about one pull request.
pub async fn look_up(repo: String, pr: u64) -> Result<PrFacts, String> {
    let json = run_gh(&view_args(&repo, pr)).await.map_err(|e| format!("查不到 {repo}#{pr}：{e}"))?;
    parse_facts(&json).ok_or_else(|| format!("{repo}#{pr} 的查詢結果讀不懂"))
}

/// Turn what an agent asked for into requests kept for their cards, and the
/// reasons for any refused. `allowed` is the configured list; `find` reads a
/// pull request. Nothing is looked up for a repository that is not listed.
pub async fn propose_with<F, Fut>(
    allowed: &[String],
    asker: Asker<'_>,
    asks: Vec<Ask>,
    now: DateTime<Utc>,
    find: F,
) -> (Vec<MergeRequest>, Vec<String>)
where
    F: Fn(String, u64) -> Fut,
    Fut: std::future::Future<Output = Result<PrFacts, String>>,
{
    let mut made = Vec::new();
    let mut rejects = Vec::new();
    for ask in asks {
        let repo = match resolve_repo(allowed, ask.repo.as_deref()) {
            Ok(repo) => repo,
            Err(why) => {
                rejects.push(why);
                continue;
            }
        };
        let facts = match find(repo.clone(), ask.pr).await {
            Ok(facts) => facts,
            Err(why) => {
                rejects.push(why);
                continue;
            }
        };
        if let Some(why) = not_mergeable_reason(ask.pr, &facts) {
            rejects.push(why);
            continue;
        }
        let kept = {
            let mut s = store();
            let kept = register_in(&mut s.list, asker, &repo, &facts, now);
            s.persist();
            kept
        };
        match kept {
            Ok(r) => made.push(r),
            Err(why) => rejects.push(why),
        }
    }
    (made, rejects)
}

/// [`propose_with`] against this process's configured list and GitHub.
pub async fn propose(asker: Asker<'_>, asks: Vec<Ask>, now: DateTime<Utc>) -> (Vec<MergeRequest>, Vec<String>) {
    let allowed = allowed_repos();
    propose_with(&allowed, asker, asks, now, look_up).await
}

/// What a confirmed press ends as, and the text the card is changed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// How the request ended.
    pub status: Status,
    /// What the card is changed to.
    pub text: String,
}

/// Carry out a confirmed request: read the pull request again, and merge only
/// if its repository is still listed and it is still the one the card was
/// made for. `find` reads it, `run` is handed the arguments of the merge.
/// The caller has already checked who pressed and taken the request
/// ([`take_for_confirm`]).
///
/// The pull request is read once more after the merge was sent, and only
/// what GitHub then shows is reported: a merge can be accepted and still be
/// waiting in a queue, and a reply can be lost after the merge went through.
pub async fn carry_out_with<F, Fut, G, Gut>(
    allowed: &[String],
    r: &MergeRequest,
    by: &str,
    find: F,
    run: G,
) -> Outcome
where
    F: Fn(String, u64) -> Fut,
    Fut: std::future::Future<Output = Result<PrFacts, String>>,
    G: FnOnce(Vec<String>) -> Gut,
    Gut: std::future::Future<Output = Result<String, String>>,
{
    let label = format!("{}#{}", r.repo, r.pr);
    // The list may have changed since the card was posted.
    if let Err(why) = resolve_repo(allowed, Some(&r.repo)) {
        return Outcome { text: format!("🚫 沒有合併 {label}：{why}"), status: Status::Void { why } };
    }
    let now_facts = match find(r.repo.clone(), r.pr).await {
        Ok(f) => f,
        Err(why) => {
            return Outcome {
                text: format!("⚠ {by} 按了合併，但沒有合併 {label}：{why}"),
                status: Status::Failed { by: by.to_string(), why },
            }
        }
    };
    if let Err(why) = still_stands(r, &now_facts) {
        return Outcome { text: format!("🚫 沒有合併 {label}：{why}"), status: Status::Void { why } };
    }
    let ran = run(merge_args(r)).await;
    let after = find(r.repo.clone(), r.pr).await;
    if matches!(&after, Ok(f) if is_merged(f)) {
        return Outcome {
            text: format!("✅ {by} 按了合併，{label} 已合併進 {TARGET_BRANCH}（提交 {}）\n{}", short(&r.head), r.url),
            status: Status::Merged { by: by.to_string() },
        };
    }
    let unknown = |why: String| Outcome {
        text: format!("❓ {by} 按了合併，{label} 有沒有合併要到 PR 頁面確認：{why}\n{}", r.url),
        status: Status::Unknown { by: by.to_string(), why },
    };
    match (ran, after) {
        (Ok(_), Ok(f)) => unknown(format!(
            "GitHub 收下了合併指令，但這支 PR 目前還是 {}（可能在排隊等檢查）",
            f.state
        )),
        (Ok(_), Err(e)) => unknown(format!("合併指令執行完了，但沒能再查一次：{e}")),
        (Err(why), Ok(_)) => Outcome {
            text: format!("⚠ {by} 按了合併，但 {label} 沒有合併成功：{why}"),
            status: Status::Failed { by: by.to_string(), why },
        },
        (Err(why), Err(e)) => unknown(format!("合併指令沒有回成功（{why}），也沒能再查一次（{e}）")),
    }
}

/// [`carry_out_with`] against GitHub, recording how it ended.
pub async fn carry_out(r: &MergeRequest, by: &str) -> Outcome {
    let allowed = allowed_repos();
    let outcome = carry_out_with(&allowed, r, by, look_up, |args| async move { run_gh(&args).await }).await;
    conclude(&r.id, outcome.status.clone());
    outcome
}

#[cfg(test)]
#[path = "merge_request_tests.rs"]
mod tests;
