//! Small pages that open inside Telegram and send what was done on them back.
//!
//! A page opened from a chat is a web page; whatever the member does on it
//! used to stay in the browser unless they typed it back. This service is
//! the way back: the page posts its result here, kage records it and hands
//! it to the main agent as a message from that member, so the agent learns
//! of it without anyone copying anything.
//!
//! - **Loopback only.** The listener binds 127.0.0.1 (not configurable) and
//!   drops any peer that is not loopback. Nothing here opens a tunnel or a
//!   public address; whoever runs kage decides whether to put an HTTPS
//!   front in front of the port.
//! - **Who.** Every data request carries Telegram's signed `initData` in
//!   `X-Tg-Init-Data`. The signature is checked against the bot token
//!   ([`auth`]), a sign-in older than `max_age_hours` is refused, and the
//!   Telegram user id must belong to exactly one configured role, one the
//!   main agent's boundary allows. Anything else gets 401 or 403 and no
//!   content.
//! - **The page is a shell.** `GET /` is static HTML with no data in it.
//! - **What a result can do.** A result is text. It is written to
//!   `<data dir>/miniapp/results.jsonl` first and then posted in the main
//!   agent's topic and queued like any message from that member
//!   ([`TopicDelivery`]). Pages cannot edit files, change settings or run
//!   anything.
//!
//! The first page is a checklist ([`checklist`]): a Markdown list file in
//! the main agent's repository, shown by section; ticked items are sent
//! back in one message. The agent, not the page, edits the file.

mod auth;
mod checklist;
mod results;

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Component, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context as _};
use chrono::{DateTime, Utc};
use hyper::body::HttpBody as _;
use hyper::{header, Body, Method, Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tracing::{info, warn};

use crate::agents::LoadedAgent;
use crate::bot::{outbound::Tg, role_resolver::resolve_role, teloxide_runner, BotServices, RoleResolution};
use crate::config::RoleSpec;
use crate::router::{check_role, BoundaryVerdict};

/// Request header carrying Telegram's signed `initData`.
pub const INIT_DATA_HEADER: &str = "x-tg-init-data";

/// Largest request body read.
const MAX_BODY_BYTES: usize = 16 * 1024;
/// Most items one send may tick — the message has to fit one Telegram message.
pub(crate) const MAX_TICKS: usize = 10;
/// How much of an item's text is quoted to the agent, in characters.
const ITEM_EXCERPT_CHARS: usize = 300;
/// How much of a section title is quoted with it.
const TITLE_EXCERPT_CHARS: usize = 40;
/// Longest free-text result, in characters.
pub(crate) const MAX_RESULT_CHARS: usize = 2000;
/// Longest page name, in characters.
const MAX_PAGE_NAME_CHARS: usize = 40;
/// Each result is queued for an agent turn; one member gets this many…
pub(crate) const RESULTS_PER_WINDOW: usize = 6;
/// …per this long.
const RESULT_WINDOW: Duration = Duration::from_secs(600);
/// An item delivered within this many hours is not delivered again.
const REPEAT_WINDOW_HOURS: i64 = 24;
/// Posting the result and queueing it. Past this the page is told it failed.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest checklist file read.
const MAX_CHECKLIST_BYTES: u64 = 1024 * 1024;

/// `miniapp:` in config.yaml. Absent = off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Nothing listens while false.
    pub enabled: bool,
    /// Local port. The service always binds 127.0.0.1.
    pub port: u16,
    /// A Telegram sign-in older than this is refused (1–168).
    pub max_age_hours: u32,
    /// The checklist's Markdown file, relative to the main agent's
    /// repository. Unset = the checklist page has nothing to show.
    pub checklist_file: Option<PathBuf>,
    /// `## ` section titles to show, in file order. Empty = every section.
    pub checklist_sections: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { enabled: false, port: 8787, max_age_hours: 24, checklist_file: None, checklist_sections: Vec::new() }
    }
}

impl Settings {
    /// Config errors as `(field, message)`; empty = fine. `other_listener`
    /// is the port of another enabled local service, if any.
    pub fn problems(&self, other_listener: Option<u16>) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if self.port == 0 {
            out.push(("port", "不能是 0".to_string()));
        }
        if self.enabled && other_listener == Some(self.port) {
            out.push(("port", format!("{} 已經被另一個本機服務用了，換一個", self.port)));
        }
        if self.max_age_hours == 0 || self.max_age_hours > 168 {
            out.push(("max_age_hours", "要在 1–168 小時之間".to_string()));
        }
        if let Some(file) = &self.checklist_file {
            let inside = !file.as_os_str().is_empty() && file.components().all(|c| matches!(c, Component::Normal(_)));
            if !inside {
                out.push(("checklist_file", "要是主助手資料夾裡的相對路徑，不能有 .. 或從 / 開始".to_string()));
            }
        }
        if self.checklist_sections.iter().any(|s| s.trim().is_empty()) {
            out.push(("checklist_sections", "不能有空的段落名".to_string()));
        }
        out
    }
}

/// Hands a result to an agent as a message from the member who sent it.
#[async_trait::async_trait]
pub(crate) trait Deliver: Send + Sync {
    async fn deliver(&self, member: &Member, text: &str) -> anyhow::Result<()>;
}

/// Posts the result in the main agent's topic and queues it through the
/// ordinary message path, under the member's own Telegram identity — the
/// same boundary, queue and turn handling as a message they typed, so
/// results sent close together are answered together, as messages typed
/// close together are.
pub(crate) struct TopicDelivery {
    bot: Tg,
    services: Arc<BotServices>,
    thread: i32,
    /// The main agent: its topic takes the message, its boundary and
    /// repository are the page's.
    agent: LoadedAgent,
}

impl TopicDelivery {
    pub(crate) fn new(bot: Tg, services: Arc<BotServices>) -> anyhow::Result<Self> {
        let agent = services
            .agents
            .iter()
            .find(|a| a.handle.name == services.routing_config.main_agent())
            .context("找不到主助手的話題")?;
        let thread = i32::try_from(agent.thread_id)?;
        let agent = agent.clone();
        Ok(Self { bot, services, thread, agent })
    }

    /// The chat and Telegram user a role posts as. Only a role with full
    /// access and one unambiguous user id.
    fn identity(&self, role: &str) -> anyhow::Result<(teloxide::types::ChatId, i64)> {
        let spec = self.services.roles.get(role).context("未登記的成員")?;
        let uid = spec
            .user_id
            .or_else(|| (spec.chat_id > 0).then_some(spec.chat_id))
            .filter(|id| *id > 0)
            .context("缺少成員的 Telegram user_id")?;
        if !matches!(resolve_role(spec.chat_id, Some(uid), &self.services.roles),
            RoleResolution::Known { name, full_access: true } if name == role)
        {
            bail!("成員身分不符")
        }
        Ok((teloxide::types::ChatId(spec.chat_id), uid))
    }
}

#[async_trait::async_trait]
impl Deliver for TopicDelivery {
    async fn deliver(&self, member: &Member, text: &str) -> anyhow::Result<()> {
        use teloxide::payloads::SendMessageSetters as _;
        let (chat, uid) = self.identity(&member.role)?;
        if uid != member.user_id {
            bail!("成員身分不符")
        }
        // The ordinary path sets a message aside, unanswered, while its
        // sender is signing a model in or the topic is collecting messages.
        // Say so before anything is posted, so the page can send it again.
        if self.services.model_auth.has_active_for(uid, chat.0).await {
            bail!("成員正在登入模型，訊息進不了助手")
        }
        let collecting = self.services.multimsg.get(i64::from(self.thread));
        if collecting.is_some_and(|open| !open.is_expired(Utc::now())) {
            bail!("話題正在收集多則訊息")
        }
        // Telegram allocates the message id, so the queued turn has a real
        // anchor in the topic and the room can see what was sent.
        let receipt = self.bot.send_plain(chat, text.to_string()).message_thread_id(self.thread).await?;
        if receipt.id.0 <= 0 || receipt.chat.id != chat {
            bail!("沒有取得回報訊息的編號")
        }
        let msg = serde_json::from_value(json!({
            "message_id": receipt.id.0, "date": receipt.date.timestamp(),
            "message_thread_id": self.thread, "is_topic_message": true,
            "chat": receipt.chat,
            // The username Telegram signed, so the sender is recorded as they
            // are on any other message.
            "from": {"id": uid, "first_name": member.role, "is_bot": false, "username": member.username},
            "text": text
        }))?;
        teloxide_runner::handle_message_update(self.bot.clone(), self.services.clone(), msg).await?;
        Ok(())
    }
}

/// Bind the service on 127.0.0.1 and serve it in the background.
///
/// `bot_token` is used once, to derive the key that checks sign-ins.
pub async fn start(
    settings: &Settings,
    bot_token: &str,
    bot: Tg,
    services: Arc<BotServices>,
) -> anyhow::Result<SocketAddr> {
    let delivery = TopicDelivery::new(bot, services.clone())?;
    let service = Service::new(
        settings.clone(),
        services.roles.clone(),
        services.data_dir.clone(),
        delivery.agent.clone(),
        auth::Verifier::from_bot_token(bot_token),
        Arc::new(delivery),
    );
    listen(service).await
}

async fn listen(service: Service) -> anyhow::Result<SocketAddr> {
    // Loopback, never configurable.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, service.settings.port))
        .await
        .with_context(|| format!("小網頁服務綁不到 127.0.0.1:{}", service.settings.port))?;
    let addr = listener.local_addr()?;
    tokio::spawn(serve(listener, Arc::new(service)));
    Ok(addr)
}

/// Only connections from this machine are served.
pub(crate) fn peer_allowed(peer: SocketAddr) -> bool {
    peer.ip().is_loopback()
}

/// A signed-in member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Member {
    pub(crate) user_id: i64,
    /// Their Telegram `@username` as signed, when they have one.
    pub(crate) username: Option<String>,
    pub(crate) role: String,
    pub(crate) full_access: bool,
}

pub(crate) struct Service {
    settings: Settings,
    roles: HashMap<String, RoleSpec>,
    data_dir: PathBuf,
    /// The main agent: only roles its boundary allows are served, and the
    /// checklist file is read under its repository.
    main_agent: LoadedAgent,
    verifier: auth::Verifier,
    delivery: Arc<dyn Deliver>,
    /// Outcomes that could not be written when they happened. They go to
    /// the file with the next result; until then a failure among them
    /// still lets its items be sent again.
    owed: std::sync::Mutex<Vec<results::Row>>,
    /// Held from reading what was already sent until the send is recorded,
    /// so two requests cannot both find an item unsent or a member under
    /// the limit.
    sending: tokio::sync::Mutex<()>,
}

impl Service {
    pub(crate) fn new(
        settings: Settings,
        roles: HashMap<String, RoleSpec>,
        data_dir: PathBuf,
        main_agent: LoadedAgent,
        verifier: auth::Verifier,
        delivery: Arc<dyn Deliver>,
    ) -> Self {
        Self {
            settings,
            roles,
            data_dir,
            main_agent,
            verifier,
            delivery,
            owed: Default::default(),
            sending: Default::default(),
        }
    }

    /// The member behind this request, or the refusal to send instead.
    fn identify(&self, headers: &header::HeaderMap) -> Result<Member, Response<Body>> {
        let init_data = headers.get(INIT_DATA_HEADER).and_then(|v| v.to_str().ok()).unwrap_or_default();
        let max_age = i64::from(self.settings.max_age_hours) * 3600;
        let signed = self.verifier.verify(init_data, Utc::now().timestamp(), max_age).map_err(|refusal| {
            let message = match refusal {
                auth::Refusal::Missing => "請從 Telegram 裡打開這一頁",
                auth::Refusal::Expired => "這次開啟已經過期，請回 Telegram 重新打開",
                auth::Refusal::Malformed | auth::Refusal::BadSignature | auth::Refusal::FromTheFuture => {
                    "無法確認身分，請回 Telegram 重新打開"
                }
            };
            refuse(StatusCode::UNAUTHORIZED, "sign_in", message)
        })?;
        let member = member_for(&self.roles, signed.user_id, signed.username)
            .ok_or_else(|| refuse(StatusCode::FORBIDDEN, "not_listed", "這個帳號不在成員名單裡"))?;
        // The pages are the main agent's: a role it does not serve in chat is
        // not served here either.
        if check_role(&self.main_agent, &member.role) != BoundaryVerdict::Allowed {
            return Err(refuse(StatusCode::FORBIDDEN, "not_allowed", "這個角色沒有開主助手"));
        }
        Ok(member)
    }

    /// The configured sections of the checklist file.
    fn sections(&self) -> Result<Vec<checklist::Section>, String> {
        let Some(relative) = &self.settings.checklist_file else {
            return Ok(Vec::new());
        };
        let root = self.main_agent.handle.repo_path.canonicalize().map_err(|e| format!("讀不到主助手的資料夾：{e}"))?;
        let file = root.join(relative).canonicalize().map_err(|e| format!("讀不到清單檔：{e}"))?;
        // A link inside the repository must not lead the page out of it.
        if !file.starts_with(&root) {
            return Err("清單檔不在主助手的資料夾裡".to_string());
        }
        let size = std::fs::metadata(&file).map_err(|e| format!("讀不到清單檔：{e}"))?.len();
        if size > MAX_CHECKLIST_BYTES {
            return Err("清單檔太大".to_string());
        }
        let raw = std::fs::read_to_string(&file).map_err(|e| format!("讀不到清單檔：{e}"))?;
        Ok(checklist::parse(&raw, &self.settings.checklist_sections))
    }

    /// Item ids this role already sent within the repeat window.
    fn already_sent(&self, role: &str) -> Result<std::collections::HashSet<String>, String> {
        let since = Utc::now() - chrono::Duration::hours(REPEAT_WINDOW_HOURS);
        // A failure that could not be written yet still frees its items.
        let unwritten_failures: std::collections::HashSet<String> = {
            let owed = self.owed.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            owed.iter().filter(|row| row.state == results::State::Failed).map(|row| row.rid.clone()).collect()
        };
        results::sent_items(&self.data_dir, role, since, &unwritten_failures)
            .map_err(|e| format!("讀不到回報紀錄：{e}"))
    }

    fn checklist(&self, member: &Member) -> Response<Body> {
        if !member.full_access {
            return json_response(
                StatusCode::OK,
                json!({"ok": true, "sections": [], "message": "這份清單沒有開給你的角色"}),
            );
        }
        if self.settings.checklist_file.is_none() {
            return json_response(
                StatusCode::OK,
                json!({"ok": true, "sections": [], "message": "還沒設定清單檔（miniapp.checklist_file）"}),
            );
        }
        let (sections, sent) = match self.sections().and_then(|s| Ok((s, self.already_sent(&member.role)?))) {
            Ok(loaded) => loaded,
            Err(message) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, "unreadable", &message),
        };
        let sections: Vec<Value> = sections
            .iter()
            .map(|section| {
                let items: Vec<Value> = section
                    .items
                    .iter()
                    .map(|item| json!({"id": item.id, "text": item.text, "sent": sent.contains(&item.id)}))
                    .collect();
                json!({"title": section.title, "items": items})
            })
            .collect();
        json_response(StatusCode::OK, json!({"ok": true, "sections": sections, "max_ticks": MAX_TICKS}))
    }

    /// `POST /api/checklist/done {"ids": [...]}` — the ticked items, sent to
    /// the agent as one message.
    async fn tick(&self, member: &Member, body: &Value) -> Response<Body> {
        if !member.full_access {
            return refuse(StatusCode::FORBIDDEN, "not_allowed", "這份清單沒有開給你的角色");
        }
        let ids: Option<Vec<&str>> =
            body.get("ids").and_then(Value::as_array).and_then(|list| list.iter().map(Value::as_str).collect());
        let Some(ids) = ids.filter(|ids| {
            !ids.is_empty() && ids.len() <= MAX_TICKS && ids.iter().all(|id| !id.is_empty() && id.len() <= 64)
        }) else {
            return refuse(StatusCode::BAD_REQUEST, "bad_request", &format!("ids 要是 1 到 {MAX_TICKS} 個項目編號"));
        };
        let _sending = self.sending.lock().await;
        let (sections, sent_before) = match self.sections().and_then(|s| Ok((s, self.already_sent(&member.role)?))) {
            Ok(loaded) => loaded,
            Err(message) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, "unreadable", &message),
        };
        // (id, section as written to the agent, place among the section's
        // open items, text)
        let mut fresh: Vec<(&str, String, usize, &str)> = Vec::new();
        let (mut already, mut gone): (Vec<&str>, Vec<&str>) = (Vec::new(), Vec::new());
        for id in ids {
            if fresh.iter().any(|(seen, _, _, _)| *seen == id) || already.contains(&id) || gone.contains(&id) {
                continue;
            }
            let found = sections.iter().enumerate().find_map(|(nth, s)| {
                let at = s.items.iter().position(|i| i.id == id)?;
                // Sections that share a title are told apart by their order.
                let namesakes = sections.iter().filter(|other| other.title == s.title).count();
                let mut title = excerpt(&s.title, TITLE_EXCERPT_CHARS);
                if namesakes > 1 {
                    let which = sections[..=nth].iter().filter(|other| other.title == s.title).count();
                    title.push_str(&format!("（同名第 {which} 段）"));
                }
                Some((title, at + 1, s.items[at].text.as_str()))
            });
            match found {
                None => gone.push(id),
                Some(_) if sent_before.contains(id) => already.push(id),
                Some((title, place, text)) => fresh.push((id, title, place, text)),
            }
        }
        if fresh.is_empty() {
            return json_response(StatusCode::OK, json!({"ok": true, "sent": [], "already": already, "gone": gone}));
        }
        if let Err(response) = self.admit(member.user_id, Utc::now()) {
            return response;
        }
        let mut text = format!("【小網頁回報】清單打勾 {} 件（做好了）：", fresh.len());
        // The place tells lines that read the same, or start the same, apart.
        for (n, (_, title, place, item)) in fresh.iter().enumerate() {
            text.push_str(&format!("\n{}. 〔{title}・第 {place} 項〕{}", n + 1, excerpt(item, ITEM_EXCERPT_CHARS)));
        }
        let sent: Vec<String> = fresh.iter().map(|(id, _, _, _)| id.to_string()).collect();
        match self.hand_over(member, "checklist", sent.clone(), text).await {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true, "sent": sent, "already": already, "gone": gone})),
            Err(response) => response,
        }
    }

    /// `POST /api/result {"page": "...", "text": "..."}` — what any page has
    /// to report, in the member's own words or the page's summary.
    async fn result(&self, member: &Member, body: &Value) -> Response<Body> {
        if !member.full_access {
            return refuse(StatusCode::FORBIDDEN, "not_allowed", "回報沒有開給你的角色");
        }
        let page = body.get("page").and_then(Value::as_str).unwrap_or_default();
        let page_ok = !page.is_empty()
            && page.chars().count() <= MAX_PAGE_NAME_CHARS
            && page.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if !page_ok {
            return refuse(StatusCode::BAD_REQUEST, "bad_request", "page 要是小寫英數、- 或 _ 組成的頁名");
        }
        let text = body.get("text").and_then(Value::as_str).unwrap_or_default().trim();
        if text.is_empty() || text.chars().count() > MAX_RESULT_CHARS {
            return refuse(StatusCode::BAD_REQUEST, "bad_request", &format!("text 要有內容，最多 {MAX_RESULT_CHARS} 個字"));
        }
        let _sending = self.sending.lock().await;
        if let Err(response) = self.admit(member.user_id, Utc::now()) {
            return response;
        }
        let text = format!("【小網頁回報｜{page}】\n{text}");
        match self.hand_over(member, page, Vec::new(), text).await {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
            Err(response) => response,
        }
    }

    /// Record the result, hand it to the agent, record how that went.
    /// Nothing is handed over that could not be written down first.
    async fn hand_over(&self, member: &Member, page: &str, items: Vec<String>, text: String) -> Result<(), Response<Body>> {
        let mut row = results::Row {
            rid: new_result_id(),
            at: Utc::now(),
            state: results::State::Received,
            user_id: member.user_id,
            role: member.role.clone(),
            page: page.to_string(),
            items,
            text,
            error: None,
        };
        self.settle_owed();
        if let Err(e) = results::append(&self.data_dir, &row) {
            warn!("miniapp: result not recorded, not delivered: {e}");
            return Err(refuse(StatusCode::SERVICE_UNAVAILABLE, "not_recorded", "現在記不下來，沒有送出；等一下再試"));
        }
        let outcome = match tokio::time::timeout(HANDOFF_TIMEOUT, self.delivery.deliver(member, &row.text)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(format!("{e:#}")),
            Err(_) => Err(format!("超過 {HANDOFF_TIMEOUT:?} 沒有送到")),
        };
        row.at = Utc::now();
        row.state = if outcome.is_ok() { results::State::Delivered } else { results::State::Failed };
        row.error = outcome.as_ref().err().cloned();
        if let Err(e) = results::append(&self.data_dir, &row) {
            warn!("miniapp: outcome of result {} not recorded yet: {e}", row.rid);
            self.owed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(row.clone());
        }
        match outcome {
            Ok(()) => {
                info!("miniapp: result from role {} (page {page}) handed to the agent", member.role);
                Ok(())
            }
            Err(e) => {
                warn!("miniapp: result {} not delivered: {e}", row.rid);
                Err(refuse(StatusCode::BAD_GATEWAY, "not_delivered", "已經記下，但沒有送到助手；等一下再送，或到 Telegram 說一聲"))
            }
        }
    }

    /// Write down the outcomes that could not be written earlier; the ones
    /// that still cannot be stay owed.
    fn settle_owed(&self) {
        let mut owed = self.owed.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        owed.retain(|row| results::append(&self.data_dir, row).is_err());
    }

    /// Whether this member may start another agent turn at `now`, or the
    /// refusal to send. Counted from the results on file — the one about to
    /// be written counts for the next — so a restart does not reset it.
    fn admit(&self, user_id: i64, now: DateTime<Utc>) -> Result<(), Response<Body>> {
        let window = chrono::Duration::from_std(RESULT_WINDOW).unwrap_or(chrono::Duration::MAX);
        match results::arrivals(&self.data_dir, user_id, now - window) {
            Ok(count) if count < RESULTS_PER_WINDOW => Ok(()),
            Ok(_) => Err(refuse(StatusCode::TOO_MANY_REQUESTS, "slow_down", "送得太頻繁，等幾分鐘再送")),
            Err(e) => {
                warn!("miniapp: results unreadable, nothing sent: {e}");
                Err(refuse(StatusCode::INTERNAL_SERVER_ERROR, "unreadable", "讀不到回報紀錄，沒有送出"))
            }
        }
    }
}

/// The one role this Telegram user id belongs to: a role naming the id, or
/// a private-chat role whose chat is that user. More than one match is
/// nobody — which role would apply must not depend on map order.
pub(crate) fn member_for(roles: &HashMap<String, RoleSpec>, user_id: i64, username: Option<String>) -> Option<Member> {
    let mut matches = roles.iter().filter(|(_, spec)| {
        spec.user_id == Some(user_id) || (spec.user_id.is_none() && spec.chat_id > 0 && spec.chat_id == user_id)
    });
    let (role, spec) = matches.next()?;
    if matches.next().is_some() {
        warn!("miniapp: Telegram user id matches more than one role; refused");
        return None;
    }
    Some(Member { user_id, username, role: role.clone(), full_access: spec.full_access })
}

/// `text` on one line, cut to `max` characters.
fn excerpt(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    flat.chars().take(max).collect::<String>() + "…"
}

fn new_result_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = Utc::now();
    format!("{}-{:x}", now.format("%Y%m%dT%H%M%S%6f"), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Serve connections until the listener fails. Non-loopback peers are
/// dropped before a byte is read.
pub(crate) async fn serve(listener: TcpListener, service: Arc<Service>) {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                warn!("miniapp: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        if !peer_allowed(peer) {
            warn!("miniapp: refused a connection from {peer}");
            continue;
        }
        let service = service.clone();
        tokio::spawn(async move {
            let handler = hyper::service::service_fn(move |req| route(service.clone(), req));
            if let Err(e) = hyper::server::conn::Http::new().http1_only(true).serve_connection(stream, handler).await {
                info!("miniapp: connection ended: {e}");
            }
        });
    }
}

async fn route(service: Arc<Service>, req: Request<Body>) -> Result<Response<Body>, Infallible> {
    let path = req.uri().path().to_string();
    let get = req.method() == Method::GET;
    let post = req.method() == Method::POST;
    Ok(match path.as_str() {
        "/" if get => page(),
        "/api/health" if get => json_response(StatusCode::OK, json!({"ok": true})),
        "/api/checklist" if get => match service.identify(req.headers()) {
            Ok(member) => service.checklist(&member),
            Err(refusal) => refusal,
        },
        "/api/checklist/done" | "/api/result" if post => {
            // Sign-in first: an unknown caller's body is never read.
            let member = match service.identify(req.headers()) {
                Ok(member) => member,
                Err(refusal) => return Ok(refusal),
            };
            let body = match read_json(req).await {
                Ok(body) => body,
                Err(refusal) => return Ok(refusal),
            };
            // On its own task: once a send is written down it is handed
            // over or recorded as failed, even if the page that asked has
            // gone away and this request is dropped.
            let free_text = path == "/api/result";
            let carried = tokio::spawn(async move {
                if free_text {
                    service.result(&member, &body).await
                } else {
                    service.tick(&member, &body).await
                }
            });
            match carried.await {
                Ok(response) => response,
                Err(e) => {
                    warn!("miniapp: a send did not finish: {e}");
                    refuse(StatusCode::INTERNAL_SERVER_ERROR, "failed", "處理到一半中斷了；到 Telegram 說一聲")
                }
            }
        }
        _ => refuse(StatusCode::NOT_FOUND, "not_found", "not found"),
    })
}

/// The request's JSON body, bounded. Only `application/json` is read: a
/// form posted from another site cannot carry that type or the sign-in
/// header without a preflight this service never answers.
async fn read_json(req: Request<Body>) -> Result<Value, Response<Body>> {
    let is_json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(';').next().is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json")));
    if !is_json {
        return Err(refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, "bad_request", "只收 application/json"));
    }
    let mut body = req.into_body();
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|_| refuse(StatusCode::BAD_REQUEST, "bad_request", "內容沒有收完整"))?;
        if bytes.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "bad_request", "內容太大"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| refuse(StatusCode::BAD_REQUEST, "bad_request", "內容不是 JSON"))
}

/// The checklist page: static, no data in it.
fn page() -> Response<Body> {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .header("referrer-policy", "no-referrer")
        .body(Body::from(include_str!("page.html")))
        .expect("static response")
}

fn json_response(status: StatusCode, body: Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Body::from(body.to_string()))
        .expect("static response")
}

fn refuse(status: StatusCode, reason: &str, message: &str) -> Response<Body> {
    json_response(status, json!({"ok": false, "reason": reason, "message": message}))
}

#[cfg(test)]
mod tests;
