
use std::collections::HashMap;
use std::sync::Arc;

use teloxide::prelude::*;
use teloxide::types::{InputFile, Message, MessageId, ParseMode};

use crate::config::RoleSpec;
use std::path::Path;

mod upload;
pub use upload::DocumentOutcome;

pub(crate) fn document_retry_at(
    error: &teloxide::RequestError,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let teloxide::RequestError::RetryAfter(wait) = error else { return None };
    let now = chrono::Utc::now();
    Some(chrono::Duration::from_std(*wait).ok().and_then(|d| now.checked_add_signed(d))
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC))
}

/// Text ready to hand to Telegram, and whether it needs HTML parse mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finalized {
    pub text: String,
    /// True only when a placeholder was actually substituted. The expander
    /// escapes as it goes, so this flag is also the signal that the text is now
    /// markup rather than prose.
    pub html: bool,
}

/// Roles are looked up by every send, and senders are constructed per-call all
/// over kage — the same reason [`crate::bot::tg_quota::global`] is process-wide.
/// Threading a role map through every call site is precisely the "remember to
/// pass it" discipline this module exists to remove.
static ROLES: std::sync::OnceLock<Arc<HashMap<String, RoleSpec>>> = std::sync::OnceLock::new();

/// Successful reaction writes remembered per inbound message. Separate
/// `JobState`s can legitimately converge on the same message (implicit batch
/// receipt + dispatch tracker); without this memo they repeat the same Bot API
/// call even though the user sees no change.
const REACTION_MEMO_LIMIT: usize = 4_096;

#[derive(Debug, Default)]
struct ReactionMemo {
    values: HashMap<(i64, i32), String>,
}

impl ReactionMemo {
    fn should_send(&self, key: (i64, i32), emoji: &str) -> bool {
        self.values.get(&key).is_none_or(|seen| seen != emoji)
    }

    fn record_success(&mut self, key: (i64, i32), emoji: &str) {
        if self.values.len() >= REACTION_MEMO_LIMIT && !self.values.contains_key(&key) {
            // Message ids are never reused within a chat. Clearing the memo is
            // safe: at worst one old message receives one redundant update;
            // unlike an unbounded map, memory use cannot grow with uptime.
            self.values.clear();
        }
        self.values.insert(key, emoji.to_string());
    }
}

/// Publish the role table for the process. Idempotent; first call wins.
pub fn install_roles(roles: HashMap<String, RoleSpec>) {
    let _ = ROLES.set(Arc::new(roles));
}

/// The installed role table, if there is one.
///
/// `None` in unit tests and in any process that never booted the adapter. A
/// missing table means placeholders pass through unexpanded — visible, and
/// therefore reportable, rather than silently deleted.
pub fn roles() -> Option<&'static HashMap<String, RoleSpec>> {
    ROLES.get().map(|a| a.as_ref())
}

pub fn finalize(text: &str) -> Finalized {
    match roles() {
        Some(roles) => finalize_with(text, roles),
        // No table installed (tests, processes that never booted the
        // adapter): run the same pipeline against an empty table so the
        // markdown rendering still happens and placeholders stay visible.
        None => finalize_with(text, &HashMap::new()),
    }
}

pub fn finalize_with(text: &str, roles: &HashMap<String, RoleSpec>) -> Finalized {
    // Already-finalized HTML (or hand-built kage HTML): a balanced text that
    // actually closes a known tag passes through untouched. This keeps the
    // pipeline idempotent — finalize on its own output must not escape the
    // markup it just produced.
    if text.contains("</") && crate::bot::tg_render::html_balanced(text) {
        return Finalized {
            text: text.to_string(),
            html: true,
        };
    }
    let expansion = crate::bot::mention::expand_mention_placeholders(text, roles);
    let rendered = crate::bot::tg_render::render_markdown(&expansion.text);
    Finalized {
        text: rendered,
        html: true,
    }
}

fn safe(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
pub(super) fn with_turn_footer(body: &str, line: &str) -> String {
    if body.is_empty() {
        return line.to_owned();
    }
    // Finalize first: even an unclosed markdown fence cannot capture the label.
    let text = finalize(body).text;
    format!("{text}\n\n<i>{}</i>", safe(line))
}

#[derive(Clone)]
pub struct Tg {
    /// Private. This is the whole mechanism.
    bot: Bot,
    upload_bot: Bot,
    upload_limits: upload::Limits,
    reaction_memo: Arc<std::sync::Mutex<ReactionMemo>>,
}

/// A failed one-shot reply, classified by whether Telegram may have accepted it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReplyFailure {
    Retry,
    Rejected,
    Unknown,
}

fn external_reply_body(
    chat_id: i64,
    thread_id: Option<i32>,
    source_chat_id: i64,
    source_message_id: i32,
    text: &str,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "chat_id": chat_id,
        "reply_parameters": { "chat_id": source_chat_id, "message_id": source_message_id }
    });
    if let Some(thread_id) = thread_id {
        body["message_thread_id"] = serde_json::json!(thread_id);
    }
    apply_api_text(&mut body, text);
    body
}

impl Tg {
    pub fn new(bot: Bot) -> Self {
        // reqwest 0.11 starts without a total timeout. Keep teloxide's TLS
        // features and connect timeout while the reader supervises uploads.
        static CLIENT: std::sync::OnceLock<reqwest11::Client> = std::sync::OnceLock::new();
        let client = CLIENT.get_or_init(|| {
            crate::http::telegram_client_builder()
                .connect_timeout(std::time::Duration::from_secs(5))
                .build()
                .expect("upload client")
        });
        let upload_bot = Bot::with_client(bot.token(), client.clone()).set_api_url(bot.api_url());
        Self {
            upload_bot,
            upload_limits: upload::Limits::default(),
            bot,
            reaction_memo: Arc::new(std::sync::Mutex::new(ReactionMemo::default())),
        }
    }

    /// Send a message. Checks already applied.
    pub fn send(
        &self,
        chat_id: ChatId,
        text: impl Into<String>,
    ) -> teloxide::requests::JsonRequest<teloxide::payloads::SendMessage> {
        let f = finalize(&text.into());
        let req = self.bot.send_message(chat_id, f.text);
        if f.html {
            req.parse_mode(ParseMode::Html)
        } else {
            req
        }
    }

    /// Reply to a specific original message. A reply sent to a different
    /// chat needs both the original chat and message id in ReplyParameters.
    pub(crate) async fn reply_once(
        &self,
        chat_id: i64,
        thread_id: Option<i32>,
        source_chat_id: i64,
        source_message_id: i32,
        text: String,
    ) -> Result<i32, ReplyFailure> {
        if chat_id == source_chat_id {
            let mut request = self.send(ChatId(chat_id), text)
                .reply_to_message_id(MessageId(source_message_id));
            if let Some(thread_id) = thread_id {
                request = request.message_thread_id(thread_id);
            }
            use teloxide::RequestError;
            return match tokio::time::timeout(std::time::Duration::from_secs(30), request).await {
                Ok(Ok(message)) => Ok(message.id.0),
                Ok(Err(RequestError::RetryAfter(_))) => Err(ReplyFailure::Retry),
                Ok(Err(RequestError::Api(_) | RequestError::MigrateToChatId(_))) => Err(ReplyFailure::Rejected),
                _ => Err(ReplyFailure::Unknown),
            };
        }

        let url = format!("{}/bot{}/sendMessage", api_root(&self.bot.api_url()), self.bot.token());
        let body = external_reply_body(chat_id, thread_id, source_chat_id, source_message_id, &text);
        let response = self.bot.client().post(url).json(&body)
            .timeout(std::time::Duration::from_secs(30)).send().await
            .map_err(|_| ReplyFailure::Unknown)?;
        let status = response.status();
        let raw = response.text().await.map_err(|_| ReplyFailure::Unknown)?;
        match send_outcome(status.as_u16(), &raw) {
            crate::bot::stream::SendOutcome::Sent(id) => Ok(id),
            crate::bot::stream::SendOutcome::RetryAfter(_) => Err(ReplyFailure::Retry),
            crate::bot::stream::SendOutcome::Failed if status.is_client_error() => Err(ReplyFailure::Rejected),
            crate::bot::stream::SendOutcome::Failed => Err(ReplyFailure::Unknown),
        }
    }

    pub(crate) fn send_plain(
        &self,
        chat_id: ChatId,
        text: impl Into<String>,
    ) -> teloxide::requests::JsonRequest<teloxide::payloads::SendMessage> {
        self.bot.send_message(chat_id, text.into())
    }

    /// Edit a message. Checks already applied — an edit can introduce a
    /// placeholder just as easily as a send.
    pub fn edit(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        text: impl Into<String>,
    ) -> teloxide::requests::JsonRequest<teloxide::payloads::EditMessageText> {
        let f = finalize(&text.into());
        let req = self.bot.edit_message_text(chat_id, message_id, f.text);
        if f.html {
            req.parse_mode(ParseMode::Html)
        } else {
            req
        }
    }

    /// Remove a message. No text, so nothing to check.
    pub fn delete(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
    ) -> teloxide::requests::JsonRequest<teloxide::payloads::DeleteMessage> {
        self.bot.delete_message(chat_id, message_id)
    }

    pub fn answer_callback_query(
        &self,
        id: impl Into<String>,
    ) -> teloxide::requests::JsonRequest<teloxide::payloads::AnswerCallbackQuery> {
        self.bot.answer_callback_query(id.into())
    }

    /// Send a document after finalizing its optional caption inside the
    /// boundary, so callers cannot append unchecked text to a request builder.
    pub async fn send_document(
        &self,
        chat_id: ChatId,
        path: &Path,
        caption: Option<&str>,
        thread_id: Option<i32>,
        reply_to_message_id: Option<i32>,
    ) -> DocumentOutcome {
        let progress = upload::Progress::new();
        let send = async {
            let document = progress.open(path).await?;
            let mut request = self.upload_bot.send_document(chat_id, document);
            if let Some(caption) = caption {
                let finalized = finalize(caption);
                request = request.caption(finalized.text);
                if finalized.html {
                    request = request.parse_mode(ParseMode::Html);
                }
            }
            if let Some(thread_id) = thread_id {
                request = request.message_thread_id(thread_id);
            }
            if let Some(reply_to_message_id) = reply_to_message_id {
                request = request
                    .reply_to_message_id(MessageId(reply_to_message_id))
                    .allow_sending_without_reply(true);
            }
            request.await
        };
        progress.receipt(send, self.upload_limits).await
    }

    pub(crate) async fn unknown_document_notice(&self, chat: ChatId, thread: Option<i32>, path: &Path) {
        self.document_notice(chat, thread, path,
            "可能已經送到了，但沒收到 Telegram 的回條，所以沒有自動重寄；沒看到再說一聲。").await;
    }

    pub(crate) async fn document_notice(&self, chat: ChatId, thread: Option<i32>, path: &Path, reason: &str) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut notice = self.send_plain(chat, format!("「{name}」{reason}"));
        if let Some(thread) = thread {
            notice = notice.message_thread_id(thread);
        }
        if let Err(error) = notice.await {
            tracing::warn!(%error, "document notice failed");
        }
    }

    /// Send a voice note (OGG/Opus). No caption, so nothing to finalize —
    /// the words were already shown as the text reply it follows.
    pub async fn send_voice(
        &self,
        chat_id: ChatId,
        voice: InputFile,
        thread_id: Option<i32>,
        reply_to_message_id: Option<i32>,
    ) -> Result<Message, teloxide::RequestError> {
        let mut request = self.bot.send_voice(chat_id, voice);
        if let Some(thread_id) = thread_id {
            request = request.message_thread_id(thread_id);
        }
        if let Some(reply_to_message_id) = reply_to_message_id {
            request = request
                .reply_to_message_id(MessageId(reply_to_message_id))
                .allow_sending_without_reply(true);
        }
        request.await
    }

    pub fn get_me(&self) -> teloxide::requests::JsonRequest<teloxide::payloads::GetMe> {
        self.bot.get_me()
    }

    pub fn set_my_commands(
        &self,
        commands: Vec<teloxide::types::BotCommand>,
    ) -> teloxide::requests::JsonRequest<teloxide::payloads::SetMyCommands> {
        self.bot.set_my_commands(commands)
    }

    pub fn send_chat_action(
        &self,
        chat_id: ChatId,
        action: teloxide::types::ChatAction,
    ) -> teloxide::requests::JsonRequest<teloxide::payloads::SendChatAction> {
        self.bot.send_chat_action(chat_id, action)
    }

    pub fn create_forum_topic(
        &self,
        chat_id: ChatId,
        name: impl Into<String>,
    ) -> teloxide::requests::JsonRequest<teloxide::payloads::CreateForumTopic> {
        self.bot
            .create_forum_topic(chat_id, name.into(), 0u32, String::new())
    }

    pub fn edit_forum_topic(
        &self,
        chat_id: ChatId,
        thread_id: i32,
    ) -> teloxide::requests::JsonRequest<teloxide::payloads::EditForumTopic> {
        self.bot.edit_forum_topic(chat_id, thread_id)
    }

    pub fn close_forum_topic(
        &self,
        chat_id: ChatId,
        thread_id: i32,
    ) -> teloxide::requests::JsonRequest<teloxide::payloads::CloseForumTopic> {
        self.bot.close_forum_topic(chat_id, thread_id)
    }

    pub fn reopen_forum_topic(
        &self,
        chat_id: ChatId,
        thread_id: i32,
    ) -> teloxide::requests::JsonRequest<teloxide::payloads::ReopenForumTopic> {
        self.bot.reopen_forum_topic(chat_id, thread_id)
    }

    pub fn delete_forum_topic(
        &self,
        chat_id: ChatId,
        thread_id: i32,
    ) -> teloxide::requests::JsonRequest<teloxide::payloads::DeleteForumTopic> {
        self.bot.delete_forum_topic(chat_id, thread_id)
    }

    /// Run teloxide's update dispatcher without exposing its raw requester.
    ///
    /// The dispatcher stops the process when its first identity request fails. The error it
    /// prints comes from teloxide with the token already taken out of the address;
    /// `a_failed_identity_request_does_not_show_the_token` holds that.
    pub async fn run_dispatcher(
        &self,
        handler: teloxide::dispatching::UpdateHandler<teloxide::RequestError>,
        dependencies: dptree::di::DependencyMap,
    ) {
        teloxide::dispatching::Dispatcher::builder(self.bot.clone(), handler)
            .dependencies(dependencies)
            .enable_ctrlc_handler()
            .build()
            .dispatch()
            .await;
    }

    /// Build the streaming transport while keeping the token inside this
    /// capability boundary.
    pub fn stream_sender<'a>(
        &'a self,
        http: &'a reqwest::Client,
        chat_id: i64,
        thread_id: Option<i32>,
        reply_to_message_id: Option<i32>,
    ) -> StreamingSender<'a> {
        StreamingSender::new(
            self.bot.token(),
            api_root(&self.bot.api_url()),
            chat_id,
            thread_id,
            reply_to_message_id,
            http,
        )
    }

    /// Download a Telegram file into `dir` without releasing the token to the
    /// adapter. Uses the Bot API address this bot is configured with. A
    /// refusal from `getFile` (for one, a file above the download limit) is
    /// returned with Telegram's own description.
    pub async fn download_file(
        &self,
        file_id: &str,
        dir: &std::path::Path,
    ) -> Result<std::path::PathBuf, String> {
        let http = crate::http::client();
        let api = self.bot.api_url();
        let api = api.as_str().trim_end_matches('/');
        let get_file_url = format!("{api}/bot{}/getFile", self.bot.token());
        let response: serde_json::Value = http
            .post(&get_file_url)
            .json(&serde_json::json!({ "file_id": file_id }))
            .send()
            .await
            .map_err(|e| format!("getFile network: {}", e.without_url()))?
            .json()
            .await
            .map_err(|e| format!("getFile parse: {}", e.without_url()))?;
        if response.get("ok").and_then(|ok| ok.as_bool()) == Some(false) {
            let description = response
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("no description");
            return Err(format!("getFile refused: {description}"));
        }
        let file_path = response
            .get("result")
            .and_then(|result| result.get("file_path"))
            .and_then(|path| path.as_str())
            .ok_or_else(|| format!("getFile response shape: {response}"))?
            .to_string();
        let download_url = format!("{api}/file/bot{}/{}", self.bot.token(), file_path);
        let response = http
            .get(download_url)
            .send()
            .await
            .map_err(|e| format!("download network: {}", e.without_url()))?;
        if !response.status().is_success() {
            return Err(format!("download status: {}", response.status()));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| format!("download bytes: {}", e.without_url()))?;
        let filename = std::path::Path::new(&file_path)
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| format!("{file_id}.bin"));
        let save_path = dir.join(filename);
        std::fs::write(&save_path, &bytes).map_err(|e| format!("save: {e}"))?;
        Ok(save_path)
    }

    /// Bot API 7 reaction support for the teloxide version used by kage.
    pub async fn set_message_reaction(
        &self,
        chat_id: i64,
        message_id: i32,
        emoji: &str,
    ) -> Result<(), String> {
        let url = format!(
            "{}/bot{}/setMessageReaction",
            self.bot.api_url().as_str().trim_end_matches('/'),
            self.bot.token()
        );
        let body = serde_json::json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "reaction": [{"type": "emoji", "emoji": emoji}],
        });
        let response = crate::http::client()
            .post(url)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("network: {e}"))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(format!("HTTP {}", response.status()))
        }
    }

    /// Set a user-visible progress reaction only when it differs from the last
    /// successful value sent for this message. The force-send method above is
    /// intentionally kept separate for implicit-batch deletion probes: those
    /// must hit Telegram even when the emoji is unchanged.
    pub async fn set_message_reaction_if_changed(
        &self,
        chat_id: i64,
        message_id: i32,
        emoji: &str,
    ) -> Result<bool, String> {
        let key = (chat_id, message_id);
        let should_send = self
            .reaction_memo
            .lock()
            .map(|memo| memo.should_send(key, emoji))
            .unwrap_or(true);
        if !should_send {
            return Ok(false);
        }
        self.set_message_reaction(chat_id, message_id, emoji).await?;
        if let Ok(mut memo) = self.reaction_memo.lock() {
            memo.record_success(key, emoji);
        }
        Ok(true)
    }
}

/// The Bot API root as teloxide itself addresses it: it joins
/// `/bot<token>/<method>` onto the configured address, so a path in the
/// address is dropped. The streaming sender builds the same address, or a
/// reply streams through one server and everything else goes to another.
fn api_root(url: &reqwest::Url) -> String {
    url.join("/")
        .map(|root| root.as_str().trim_end_matches('/').to_string())
        .unwrap_or_else(|_| url.as_str().trim_end_matches('/').to_string())
}

/// Raw-HTTP streaming transport owned by the Telegram capability boundary.
/// Its token and fields never leave this module.
pub struct StreamingSender<'a> {
    bot_token: &'a str,
    /// Bot API root without a trailing slash — the one the teloxide client
    /// uses, `https://api.telegram.org` in production.
    api_base: String,
    chat_id: i64,
    thread_id: Option<i32>,
    reply_to_message_id: Option<i32>,
    http: &'a reqwest::Client,
}

impl<'a> StreamingSender<'a> {
    fn new(
        bot_token: &'a str,
        api_base: String,
        chat_id: i64,
        thread_id: Option<i32>,
        reply_to_message_id: Option<i32>,
        http: &'a reqwest::Client,
    ) -> Self {
        Self {
            bot_token,
            api_base,
            chat_id,
            thread_id,
            reply_to_message_id,
            http,
        }
    }
}

#[async_trait::async_trait]
impl crate::bot::stream::TgSender for StreamingSender<'_> {
    async fn send_message(&self, text: &str) -> crate::bot::stream::SendOutcome {
        crate::bot::tg_quota::global().acquire(self.chat_id).await;
        let url = format!("{}/bot{}/sendMessage", self.api_base, self.bot_token);
        let mut body = serde_json::json!({ "chat_id": self.chat_id });
        apply_api_text(&mut body, text);
        if let Some(thread_id) = self.thread_id {
            body["message_thread_id"] = serde_json::json!(thread_id);
        }
        if let Some(reply_to) = self.reply_to_message_id {
            // The quote is optional: the quoted message can be gone by now,
            // and Telegram would refuse this send and every retry of it.
            body["reply_parameters"] = serde_json::json!({
                "message_id": reply_to,
                "allow_sending_without_reply": true,
            });
        }
        let response = match self.http.post(url).json(&body).send().await {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(
                    target: "kage::bot::stream",
                    method = "sendMessage",
                    error = %error.without_url(),
                    "TG network error"
                );
                return crate::bot::stream::SendOutcome::Failed;
            }
        };
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        // The pump decides what to do next — wait out a 429 and send again.
        let outcome = send_outcome(status.as_u16(), &body);
        if !matches!(outcome, crate::bot::stream::SendOutcome::Sent(_)) {
            tracing::warn!(
                target: "kage::bot::stream",
                method = "sendMessage",
                %status,
                ?outcome,
                reason = %refusal_reason(&body),
                "TG did not post the message"
            );
        }
        outcome
    }

    async fn edit_message(
        &self,
        message_id: i32,
        text: &str,
    ) -> crate::bot::stream::EditOutcome {
        crate::bot::tg_quota::global().acquire(self.chat_id).await;
        let url = format!(
            "{}/bot{}/editMessageText",
            self.api_base, self.bot_token
        );
        let mut body = serde_json::json!({
            "chat_id": self.chat_id,
            "message_id": message_id,
        });
        apply_api_text(&mut body, text);
        let response = match self.http.post(url).json(&body).send().await {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(
                    target: "kage::bot::stream",
                    error = %error.without_url(),
                    "editMessageText network error"
                );
                return crate::bot::stream::EditOutcome::Failed;
            }
        };
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        // The pump decides what to do next — wait out a 429 and send the
        // edit again, or leave the text for the next edit to carry.
        let outcome = edit_outcome(status.as_u16(), &body);
        if outcome != crate::bot::stream::EditOutcome::Delivered {
            tracing::warn!(
                target: "kage::bot::stream",
                %status,
                ?outcome,
                "editMessageText not applied"
            );
        }
        outcome
    }
}

/// What one `editMessageText` response means for the message on screen.
///
/// A 429 says how long to wait in `parameters.retry_after` (30 s when it is
/// missing). "message is not modified" is a 400, but the message already
/// shows exactly this text, so it counts as delivered.
fn edit_outcome(status: u16, body: &str) -> crate::bot::stream::EditOutcome {
    use crate::bot::stream::EditOutcome;
    if (200..300).contains(&status) {
        return EditOutcome::Delivered;
    }
    if status == 429 {
        let secs = parse_retry_after(body).unwrap_or(30);
        return EditOutcome::RetryAfter(std::time::Duration::from_secs(secs));
    }
    if status == 400 && body.contains("message is not modified") {
        return EditOutcome::Delivered;
    }
    EditOutcome::Failed
}

/// What one `sendMessage` response means: posted with this id, a 429 with the
/// wait Telegram asked for (30 s when it is missing), or refused.
fn send_outcome(status: u16, body: &str) -> crate::bot::stream::SendOutcome {
    use crate::bot::stream::SendOutcome;
    if (200..300).contains(&status) {
        return serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|json| json.get("result")?.get("message_id")?.as_i64())
            .map_or(SendOutcome::Failed, |id| SendOutcome::Sent(id as i32));
    }
    if status == 429 {
        let secs = parse_retry_after(body).unwrap_or(30);
        return SendOutcome::RetryAfter(std::time::Duration::from_secs(secs));
    }
    SendOutcome::Failed
}

/// Telegram's own words for a refused call (`description`), or nothing when
/// the answer is not its JSON.
fn refusal_reason(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|json| Some(json.get("description")?.as_str()?.to_string()))
        .unwrap_or_default()
}

fn parse_retry_after(body: &str) -> Option<u64> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value.get("parameters")?.get("retry_after")?.as_u64()
}

/// The `text` + `parse_mode` fields for callers that POST to the Bot API
/// directly instead of going through teloxide.
///
/// Same checks, same single place. Raw-HTTP senders exist for good reasons
/// (the stream pump predates the teloxide client here, the boot notice runs
/// before one exists) — but "we build the JSON by hand" was never a reason to
/// skip the checks.
pub fn api_text_fields(text: &str) -> serde_json::Value {
    let f = finalize(text);
    if f.html {
        serde_json::json!({ "text": f.text, "parse_mode": "HTML" })
    } else {
        serde_json::json!({ "text": f.text })
    }
}

/// Merge [`api_text_fields`] into an existing JSON body.
pub fn apply_api_text(body: &mut serde_json::Value, text: &str) {
    let fields = api_text_fields(text);
    if let (Some(dst), Some(src)) = (body.as_object_mut(), fields.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pairing_replay_polling_keeps_a_queued_topic_message() {
        use crate::bot::action_cards::tests::{request, respond};
        use futures_util::StreamExt;
        use teloxide::update_listeners::{AsUpdateStream, Polling};
        use std::time::Duration;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
        let bot = teloxide::Bot::new("123:test").set_api_url(url);
        let mut polling = Polling::builder(bot).timeout(Duration::from_secs(10)).build();
        let mut updates = polling.as_stream();
        let server = async {
            let (socket, first) = request(&listener).await;
            assert_eq!(first["offset"], 0);
            let reply = serde_json::json!({"ok":true,"result":[{"update_id":81,"message":{
                "message_id":42, "date":1, "message_thread_id":23, "is_topic_message":true,
                "chat":{"id":-123,"type":"supergroup","title":"Lab","is_forum":true},
                "text":"/hello@ExampleBot B"}}]});
            respond(socket, &reply.to_string()).await;
        };
        let (update, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(updates.next(), server)
        }).await.unwrap();
        let teloxide::types::UpdateKind::Message(msg) = update.unwrap().unwrap().kind else {
            panic!("expected the pending forum message");
        };
        assert_eq!(msg.text(), Some("/hello@ExampleBot B"));
        assert_eq!(msg.thread_id, Some(23));
    }

    fn roles() -> HashMap<String, RoleSpec> {
        let mut m = HashMap::new();
        m.insert(
            "partner".to_string(),
            RoleSpec {
                chat_id: 100,
                user_id: Some(1000000003),
                display_name: Some("小藍".into()),
                ..Default::default()
            },
        );
        m
    }

    #[test]
    fn a_placeholder_becomes_a_real_mention() {
        let f = finalize_with("{{mention:partner}} 早安", &roles());
        assert!(f.html, "markup needs HTML parse mode or it shows as text");
        assert!(f.text.contains("tg://user?id=1000000003"));
        assert!(f.text.contains("小藍"));
        assert!(!f.text.contains("{{mention:"));
    }

    #[test]
    fn text_without_placeholders_comes_back_byte_identical() {
        let raw = "今天走了 8.2 公里，比昨天多 30%";
        let f = finalize_with(raw, &roles());
        assert_eq!(f.text, raw);
        assert!(f.html, "every message ships with parse_mode=HTML now");
    }

    /// Angle brackets in prose must still DISPLAY as typed. Under HTML mode
    /// that means they are escaped in the wire text — `&lt;` renders as `<`.
    /// What must never happen is a bare `<` reaching TG's parser (rejected
    /// message) or double-escaping (`&amp;lt;` showing as `&lt;`).
    #[test]
    fn prose_containing_angle_brackets_displays_as_typed() {
        let raw = "if x < 3 && y > 1 then";
        let f = finalize_with(raw, &roles());
        assert!(f.html);
        assert_eq!(f.text, "if x &lt; 3 &amp;&amp; y &gt; 1 then");
        assert!(!f.text.contains("&amp;lt;"), "double-escape: {}", f.text);
        assert!(crate::bot::tg_render::html_balanced(&f.text));
    }

    #[test]
    fn markdown_bold_and_tables_are_rendered_at_the_door() {
        let f = finalize_with("**重點**：\n| a | b |\n|---|---|\n| x | y |", &roles());
        assert!(f.html);
        assert!(f.text.contains("<b>重點</b>"), "{}", f.text);
        assert!(!f.text.contains('|'), "tables must re-flow to lines: {}", f.text);
    }

    /// Mention + markdown in the same reply: both pipelines must compose.
    #[test]
    fn mention_and_markdown_compose() {
        let f = finalize_with("{{mention:partner}} 看 **這個** `x<y`", &roles());
        assert!(f.html);
        assert!(f.text.contains("tg://user?id=1000000003"), "{}", f.text);
        assert!(f.text.contains("<b>這個</b>"), "{}", f.text);
        assert!(f.text.contains("<code>x&lt;y</code>"), "{}", f.text);
        assert!(crate::bot::tg_render::html_balanced(&f.text));
    }

    /// Installed underneath callers that already expand, so it must survive
    /// seeing its own output.
    #[test]
    fn running_it_twice_does_not_double_escape() {
        let once = finalize_with("{{mention:partner}} 早安", &roles());
        let twice = finalize_with(&once.text, &roles());
        assert_eq!(twice.text, once.text, "the second pass must be a no-op");
        assert!(
            !twice.text.contains("&lt;a"),
            "it escaped the markup the first pass produced: {}",
            twice.text
        );
    }

    /// An unknown role is left visible rather than deleted — a missing ping the
    /// owner can see beats one that silently never happened.
    #[test]
    fn an_unknown_role_is_left_alone() {
        let f = finalize_with("{{mention:nobody}} 在嗎", &roles());
        assert!(f.text.contains("nobody"), "got: {}", f.text);
    }

    #[test]
    fn with_no_role_table_installed_text_passes_through() {
        // `finalize` (not `finalize_with`) in a process that never booted.
        let raw = "{{mention:partner}} 早安";
        if roles_installed() {
            return; // another test in this binary installed one
        }
        let f = finalize(raw);
        assert_eq!(f.text, raw, "unexpanded and visible, never dropped");
    }

    fn roles_installed() -> bool {
        super::roles().is_some()
    }

    #[test]
    fn reaction_memo_skips_only_a_successful_duplicate() {
        let mut memo = ReactionMemo::default();
        let key = (-100_i64, 42_i32);
        assert!(memo.should_send(key, "👀"));
        memo.record_success(key, "👀");
        assert!(!memo.should_send(key, "👀"));
        assert!(memo.should_send(key, "🤔"));
    }

    #[test]
    fn receipt_reaction_does_not_block_the_next_state_reaction() {
        let mut memo = ReactionMemo::default();
        let key = (-100_i64, 7_i32);
        memo.record_success(key, "🫡");
        assert!(memo.should_send(key, "👀"));
        assert!(!memo.should_send(key, "🫡"));
    }

    #[test]
    fn reaction_memo_is_bounded() {
        let mut memo = ReactionMemo::default();
        for id in 0..=REACTION_MEMO_LIMIT as i32 {
            memo.record_success((-100, id), "👀");
        }
        assert!(memo.values.len() <= REACTION_MEMO_LIMIT);
    }
}

#[cfg(test)]
const SENDS_OUTSIDE_OUTBOUND: &[(&str, &str)] = &[];

#[cfg(test)]
mod boundary_guard {
    use super::SENDS_OUTSIDE_OUTBOUND;

    /// Files (non-test halves) that talk to Telegram without an `outbound::`
    /// helper.
    fn offenders() -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![std::path::PathBuf::from("src")];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                if p.extension().is_none_or(|x| x != "rs") {
                    continue;
                }
                let rel = p.to_string_lossy().replace('\\', "/");
                if rel == "src/bot/outbound.rs" {
                    continue;
                }
                let Ok(src) = std::fs::read_to_string(&p) else {
                    continue;
                };
                // A test asserting on source text is not a send site.
                let body = match src.find("#[cfg(test)]") {
                    Some(i) => &src[..i],
                    None => &src[..],
                };
                // A teloxide request built straight off a Bot handle.
                let raw_builder = body.contains("bot.send_message(")
                    || body.contains("bot.edit_message_text(");
                // Hand-rolled POSTs to the Bot API. Counted, not just
                // detected: a file with two raw sends and one helper call used
                // to pass, and that is exactly the half-migrated state this
                // guard exists to catch.
                let raw_http = body.matches("/sendMessage").count()
                    + body.matches("/editMessageText").count();
                let helper_calls = body.matches("outbound::apply_api_text(").count();
                if raw_builder || helper_calls < raw_http {
                    out.push(rel);
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }


    /// `needle` appears in `line` and is not the prefix of a longer identifier.
    fn ends_the_word(line: &str, needle: &str) -> bool {
        let mut from = 0;
        while let Some(i) = line[from..].find(needle) {
            let at = from + i + needle.len();
            match line[at..].chars().next() {
                Some(c) if c.is_alphanumeric() || c == '_' => {}
                _ => return true,
            }
            from = at;
        }
        false
    }

    #[test]
    fn no_module_outside_outbound_holds_a_raw_bot() {
        let mut offenders = Vec::new();
        let mut stack = vec![std::path::PathBuf::from("src")];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                if p.extension().is_none_or(|x| x != "rs") {
                    continue;
                }
                let rel = p.to_string_lossy().replace('\\', "/");
                // `outbound` owns it; `main` constructs the one raw Bot and
                // immediately seals it in Tg.
                if matches!(
                    rel.as_str(),
                    "src/bot/outbound.rs" | "src/main.rs"
                ) {
                    continue;
                }
                let Ok(src) = std::fs::read_to_string(&p) else {
                    continue;
                };
                let body = match src.find("#[cfg(test)]") {
                    Some(i) => &src[..i],
                    None => &src[..],
                };
                // A signature or field typed as the raw handle. Comments are
                // skipped and `Bot` must be the whole word — `&BotServices`
                // is not a bot handle, and the first version of this guard
                // flagged it.
                let holds_raw = body.lines().any(|l| {
                    let l = l.trim();
                    if l.starts_with("//") || l.starts_with("///") {
                        return false;
                    }
                    ends_the_word(l, ": &Bot") || ends_the_word(l, ": Bot") || l.contains("Bot::new(")
                });
                if holds_raw {
                    offenders.push(rel);
                }
            }
        }
        offenders.sort();
        offenders.dedup();
        assert!(
            offenders.is_empty(),
            "these hold teloxide's `Bot` directly, which means they can write \
             their own send:\n  {}\n\nTake a `&Tg` instead. The point is not \
             that hand-rolling a send is discouraged — it is that it should not \
             compile.",
            offenders.join("\n  ")
        );
    }

    /// The lock is worth nothing if it hands the key back out.
    #[test]
    fn the_handle_offers_no_general_escape_hatch() {
        let src = include_str!("outbound.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let start = body.find("impl Tg {").expect("the handle must exist");
        let block = &body[start..];
        assert!(
            !block.contains("pub fn raw(") && !block.contains("pub fn bot("),
            "an accessor that returns the `Bot` reopens exactly the hole this closes"
        );
        assert!(
            !block.contains("pub fn token("),
            "the token is a stronger escape hatch than raw Bot: it lets any \
             module hand-roll every Bot API call"
        );
        assert!(
            !block.contains("listener_handle"),
            "even a receive-only raw Bot accessor can send; Tg must build the \
             dispatcher internally instead"
        );
        let runner = include_str!("teloxide_runner.rs");
        let rbody = &runner[..runner.find("#[cfg(test)]").unwrap_or(runner.len())];
        assert!(
            rbody.contains("bot.run_dispatcher(handler, deps).await")
                && !rbody.contains("Dispatcher::builder("),
            "the adapter must ask Tg to run the listener without receiving a raw Bot"
        );
    }

    /// Returning teloxide's document request builder lets a caller append a
    /// caption after the boundary ran. Keep caption construction and the await
    /// inside `Tg`, exactly like text sends and edits.
    #[test]
    fn document_captions_are_finalized_inside_the_boundary() {
        let src = include_str!("outbound.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let at = body
            .find("pub async fn send_document(")
            .expect("document sends must be completed inside Tg");
        let window: String = body[at..].chars().take(1400).collect();
        assert!(window.contains("let finalized = finalize(caption)"), "{window}");
        assert!(window.contains("request.await"), "{window}");
        assert!(
            !window.contains("MultipartRequest<teloxide::payloads::SendDocument>"),
            "a returned builder can grow an unchecked caption: {window}"
        );
    }

    /// The rule: there is one way to send, and it has already run the checks.
    #[test]
    fn nothing_reaches_telegram_except_through_outbound() {
        let found = offenders();
        if found.is_empty() && !std::path::Path::new("src/bot/outbound.rs").exists() {
            return; // no source tree here
        }
        let excused: Vec<&str> = SENDS_OUTSIDE_OUTBOUND.iter().map(|(f, _)| *f).collect();
        let bad: Vec<&str> = found
            .iter()
            .map(|s| s.as_str())
            .filter(|f| !excused.contains(f))
            .collect();
        assert!(
            bad.is_empty(),
            "these build a Telegram send themselves instead of going through \
             `outbound`:\n  {}\n\n\
             Use `outbound::msg(&bot, chat, text)` / `outbound::edit(…)`, or \
             `outbound::apply_api_text(&mut body, text)` when POSTing by hand. \
             The point is that a new model, channel or message type gets the \
             checks without anyone remembering to add them.",
            bad.join("\n  ")
        );
    }

    /// The check itself must exist in exactly one module, or "one place" is a
    /// story rather than a fact.
    #[test]
    fn the_check_lives_in_one_module_only() {
        let mut stack = vec![std::path::PathBuf::from("src")];
        let mut callers = Vec::new();
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                if p.extension().is_none_or(|x| x != "rs") {
                    continue;
                }
                let rel = p.to_string_lossy().replace('\\', "/");
                if rel == "src/bot/outbound.rs" {
                    continue;
                }
                let Ok(src) = std::fs::read_to_string(&p) else {
                    continue;
                };
                let body = match src.find("#[cfg(test)]") {
                    Some(i) => &src[..i],
                    None => &src[..],
                };
                if body.contains("outbound::finalize(") {
                    callers.push(rel);
                }
            }
        }
        assert!(
            callers.is_empty(),
            "`finalize` is called outside `outbound`:\n  {}\n\nThat is the \
             per-caller pattern again — it works until someone adds a site and \
             forgets. Send through `outbound::msg` / `edit` / `apply_api_text` \
             instead.",
            callers.join("\n  ")
        );
    }

    /// The helpers have to actually run the check, or everything above is
    /// theatre.
    #[test]
    fn the_helpers_run_the_check_before_building_the_request() {
        let src = include_str!("outbound.rs");
        let body = match src.find("#[cfg(test)]") {
            Some(i) => &src[..i],
            None => src,
        };
        for (helper, sender) in [
            ("pub fn send(", "bot.send_message("),
            ("pub fn edit(", "bot.edit_message_text("),
        ] {
            let at = body.find(helper).unwrap_or_else(|| panic!("{helper} missing"));
            let rest = &body[at..];
            let end = rest.find("\n}\n").unwrap_or(rest.len());
            let f = &rest[..end];
            let fin = f
                .find("finalize(")
                .unwrap_or_else(|| panic!("{helper} does not run the check"));
            let send = f
                .find(sender)
                .unwrap_or_else(|| panic!("{helper} does not build the request"));
            assert!(fin < send, "{helper} checks after building the request");
            assert!(
                f.contains("ParseMode::Html"),
                "{helper} must switch to HTML when the check produced markup"
            );
        }
        assert!(
            body.contains("pub fn api_text_fields(") && body.contains("finalize(text)"),
            "the raw-HTTP path needs the same check"
        );
    }

    /// Installing the role table is what makes any of this do anything.
    #[test]
    fn the_role_table_is_installed_at_startup() {
        let runner = include_str!("teloxide_runner.rs");
        assert!(
            runner.contains("outbound::install_roles("),
            "without this there are no roles and every placeholder silently \
             passes through unexpanded"
        );
    }
}

#[cfg(test)]
mod edit_outcome_tests {
    use super::{edit_outcome, send_outcome};
    use crate::bot::stream::{EditOutcome, SendOutcome};
    use std::time::Duration;

    #[test]
    fn an_accepted_edit_is_delivered() {
        assert_eq!(edit_outcome(200, r#"{"ok":true}"#), EditOutcome::Delivered);
    }

    #[test]
    fn a_429_reports_the_wait_telegram_asked_for() {
        let body = r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 3","parameters":{"retry_after":3}}"#;
        assert_eq!(edit_outcome(429, body), EditOutcome::RetryAfter(Duration::from_secs(3)));
    }

    #[test]
    fn a_429_without_a_wait_still_waits() {
        assert_eq!(edit_outcome(429, "<html>"), EditOutcome::RetryAfter(Duration::from_secs(30)));
    }

    #[test]
    fn not_modified_means_the_message_already_shows_it() {
        let body = r#"{"ok":false,"error_code":400,"description":"Bad Request: message is not modified: specified new message content and reply markup are exactly the same as a current content and reply markup of the message"}"#;
        assert_eq!(edit_outcome(400, body), EditOutcome::Delivered);
    }

    #[test]
    fn other_refusals_fail() {
        let gone = r#"{"ok":false,"error_code":400,"description":"Bad Request: message to edit not found"}"#;
        assert_eq!(edit_outcome(400, gone), EditOutcome::Failed);
        assert_eq!(edit_outcome(500, ""), EditOutcome::Failed);
        assert_eq!(edit_outcome(403, "message is not modified"), EditOutcome::Failed);
    }

    #[test]
    fn a_posted_message_reports_its_id() {
        let body = r#"{"ok":true,"result":{"message_id":77,"date":1,"chat":{"id":-1,"type":"supergroup","title":"t"},"text":"x"}}"#;
        assert_eq!(send_outcome(200, body), SendOutcome::Sent(77));
        // Accepted but no id to record: not counted as on screen.
        assert_eq!(send_outcome(200, r#"{"ok":true}"#), SendOutcome::Failed);
    }

    #[test]
    fn a_429_on_a_new_message_reports_the_wait() {
        let body = r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 22","parameters":{"retry_after":22}}"#;
        assert_eq!(send_outcome(429, body), SendOutcome::RetryAfter(Duration::from_secs(22)));
        assert_eq!(send_outcome(429, ""), SendOutcome::RetryAfter(Duration::from_secs(30)));
    }

    #[test]
    fn other_refusals_of_a_new_message_fail() {
        let gone = r#"{"ok":false,"error_code":400,"description":"Bad Request: message thread not found"}"#;
        assert_eq!(send_outcome(400, gone), SendOutcome::Failed);
        assert_eq!(send_outcome(500, ""), SendOutcome::Failed);
    }

    #[test]
    fn proactive_private_delivery_replies_to_the_group_message_only_in_the_dm() {
        let wire = super::external_reply_body(507, None, -827, 41, "Quartz timetable confirmed.");
        assert_eq!(wire["chat_id"], 507);
        assert_eq!(wire["reply_parameters"], serde_json::json!({"chat_id": -827, "message_id": 41}));
        assert_eq!(wire["text"], "Quartz timetable confirmed.");
        assert!(wire.get("message_thread_id").is_none());
    }

    /// The real streaming sender against a stand-in Telegram: what it reports
    /// is what the pump acts on. A check on the source text could not tell an
    /// early `return Delivered` on a 429 from the real thing; this can. An
    /// edit that did not land leaves a warning in the log; one that did, none.
    #[tokio::test]
    async fn the_streaming_sender_reports_what_telegram_answered() {
        use crate::bot::action_cards::tests::request;
        use tokio::io::AsyncWriteExt;
        let cases = [
            (
                "429 Too Many Requests",
                r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 3","parameters":{"retry_after":3}}"#,
                EditOutcome::RetryAfter(Duration::from_secs(3)),
            ),
            (
                "200 OK",
                r#"{"ok":true,"result":{"message_id":41,"date":1,"chat":{"id":-123,"type":"supergroup","title":"test"},"text":"x"}}"#,
                EditOutcome::Delivered,
            ),
            (
                "400 Bad Request",
                r#"{"ok":false,"error_code":400,"description":"Bad Request: message is not modified: specified new message content and reply markup are exactly the same as a current content and reply markup of the message"}"#,
                EditOutcome::Delivered,
            ),
            (
                "400 Bad Request",
                r#"{"ok":false,"error_code":400,"description":"Bad Request: message to edit not found"}"#,
                EditOutcome::Failed,
            ),
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let tg = super::Tg::new(teloxide::Bot::new("123:test").set_api_url(base.parse().unwrap()));
        let http = crate::http::client();
        let answers: Vec<(&str, &str)> = cases.iter().map(|(status, body, _)| (*status, *body)).collect();
        let server = tokio::spawn(async move {
            let mut asked = Vec::new();
            for (status, body) in answers {
                let (mut stream, request_body) = request(&listener).await;
                asked.push(request_body);
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
            asked
        });
        let (logs, _guard) = crate::bot::stream::test_support::capture_logs();
        for (n, (status, _, expected)) in cases.iter().enumerate() {
            // A chat of its own per edit: the shared pacing allows one call
            // per chat per second, and this test is not about pacing.
            let sender = tg.stream_sender(&http, -9_392_000 - n as i64, None, None);
            let got = crate::bot::stream::TgSender::edit_message(&sender, 41, "x").await;
            assert_eq!(got, *expected, "Telegram answered {status}");
            // The log is where a refused edit can be found afterwards.
            let logged = logs.take();
            assert_eq!(
                logged.contains("WARN"),
                *expected != EditOutcome::Delivered,
                "only an edit that did not land is logged; Telegram answered {status}: {logged:?}"
            );
        }
        let asked = tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
        assert!(asked.iter().all(|body| body["message_id"] == 41), "{asked:?}");
    }

    /// A segment whose last edit never landed is recorded under the id of the
    /// new message, so that id has to be the one Telegram gave it. A 429 comes
    /// back with the wait Telegram asked for, so the pump can wait it out and
    /// send again instead of giving the message up.
    #[tokio::test]
    async fn the_streaming_sender_returns_the_id_telegram_gave_the_new_message() {
        use crate::bot::action_cards::tests::{request, respond};
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let tg = super::Tg::new(teloxide::Bot::new("123:test").set_api_url(base.parse().unwrap()));
        let http = crate::http::client();
        let server = tokio::spawn(async move {
            let (stream, posted) = request(&listener).await;
            respond(
                stream,
                r#"{"ok":true,"result":{"message_id":4242,"date":1,"chat":{"id":-123,"type":"supergroup","title":"test"},"text":"x"}}"#,
            )
            .await;
            let (mut stream, _) = request(&listener).await;
            let refusal = r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 3","parameters":{"retry_after":3}}"#;
            let reply = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{refusal}",
                refusal.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
            posted
        });
        // A chat of its own per send: the shared pacing allows one call per
        // chat per second, and this test is not about pacing.
        let sender = tg.stream_sender(&http, -9_392_010, None, None);
        let first = crate::bot::stream::TgSender::send_message(&sender, "x").await;
        assert_eq!(first, SendOutcome::Sent(4242), "Telegram accepted the message as 4242");
        let sender = tg.stream_sender(&http, -9_392_011, None, None);
        let second = crate::bot::stream::TgSender::send_message(&sender, "x").await;
        assert_eq!(
            second,
            SendOutcome::RetryAfter(Duration::from_secs(3)),
            "Telegram asked for 3 s before the next message"
        );
        let posted = tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
        assert_eq!(posted["chat_id"], -9_392_010, "{posted:?}");
    }

    /// teloxide puts `/bot<token>/<method>` on the root of the API address
    /// (`Url::join` with an absolute path), so a path in the address is
    /// dropped. The streaming sender has to talk to the same place, or a
    /// reply streams through one server and everything else goes to another.
    #[test]
    fn the_streaming_sender_drops_a_path_in_the_api_address_like_teloxide() {
        let http = crate::http::client();
        for (configured, root) in [
            ("http://127.0.0.1:8081/", "http://127.0.0.1:8081"),
            ("http://127.0.0.1:8081/relay/v2/", "http://127.0.0.1:8081"),
            ("https://example.test/tg?x=1", "https://example.test"),
        ] {
            let bot = teloxide::Bot::new("123:test").set_api_url(configured.parse().unwrap());
            let tg = super::Tg::new(bot.clone());
            let sender = tg.stream_sender(&http, 1, None, None);
            assert_eq!(sender.api_base, root, "configured {configured}");
            // The address teloxide itself calls for a method.
            let teloxide_url = bot.api_url().join("/bot123:test/sendMessage").unwrap();
            assert_eq!(
                format!("{}/bot123:test/sendMessage", sender.api_base),
                teloxide_url.as_str(),
                "configured {configured}"
            );
        }
    }

    /// The message a reply quotes can be gone by the time the reply is ready
    /// (deleted by its sender, or a card kage itself replaced). Telegram
    /// refuses such a send unless it is told the quote is optional, and the
    /// same request is refused on every retry.
    #[tokio::test]
    async fn the_streaming_sender_still_posts_when_the_quoted_message_is_gone() {
        use crate::bot::action_cards::tests::{request, respond};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let tg = super::Tg::new(teloxide::Bot::new("123:test").set_api_url(base.parse().unwrap()));
        let http = crate::http::client();
        let server = tokio::spawn(async move {
            let (stream, posted) = request(&listener).await;
            respond(
                stream,
                r#"{"ok":true,"result":{"message_id":4243,"date":1,"chat":{"id":-123,"type":"supergroup","title":"test"},"text":"x"}}"#,
            )
            .await;
            posted
        });
        let sender = tg.stream_sender(&http, -9_392_020, Some(7), Some(41));
        let sent = crate::bot::stream::TgSender::send_message(&sender, "x").await;
        assert_eq!(sent, SendOutcome::Sent(4243));
        let posted = tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
        assert_eq!(
            posted["reply_parameters"],
            serde_json::json!({ "message_id": 41, "allow_sending_without_reply": true }),
            "{posted:?}"
        );
        assert_eq!(posted["message_thread_id"], 7, "{posted:?}");
    }

    /// A refused send says why in the log: the status alone (400) does not
    /// tell a missing quote from a malformed text.
    #[test]
    fn a_refused_send_is_logged_with_telegrams_reason() {
        assert_eq!(
            super::refusal_reason(r#"{"ok":false,"error_code":400,"description":"Bad Request: message to be replied not found"}"#),
            "Bad Request: message to be replied not found"
        );
        assert_eq!(super::refusal_reason("<html>bad gateway</html>"), "");
        let src = include_str!("outbound.rs");
        let body = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len())];
        let send = &body[body.find("async fn send_message(&self, text: &str)").expect("the streaming send")..];
        let send = &send[..send.find("async fn edit_message(").expect("the streaming edit follows")];
        assert!(send.contains(&["reason = %refusal_", "reason(&body)"].concat()), "the reason is on the warning");
    }

    /// Files and voice notes quote a message too, and are refused the same
    /// way when it is gone.
    #[test]
    fn files_and_voice_notes_are_still_sent_when_the_quoted_message_is_gone() {
        let src = include_str!("outbound.rs");
        let body = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len())];
        let flat: String = body.split_whitespace().collect();
        let quoted = [".reply_to_message_id(MessageId(", "reply_to_message_id))"].concat();
        let optional = format!("{quoted}.allow_sending_without_reply(true)");
        assert_eq!(flat.matches(&quoted).count(), 2, "sendDocument and sendVoice");
        assert_eq!(flat.matches(&optional).count(), 2, "both say the quote is optional");
    }

    #[test]
    fn the_streaming_sender_talks_to_telegram_by_default() {
        let tg = super::Tg::new(teloxide::Bot::new("123:test"));
        let http = crate::http::client();
        assert_eq!(tg.stream_sender(&http, 1, None, None).api_base, "https://api.telegram.org");
    }
}

#[cfg(test)]
mod startup_error_tests {
    /// The token is part of every request address. One secret has the shape of a real token,
    /// the other does not: neither may appear in what a failed request prints.
    #[tokio::test]
    async fn a_failed_identity_request_does_not_show_the_token() {
        for secret in ["x".repeat(35), "zz-odd-shape-zz".to_string()] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            drop(listener);
            let bot = teloxide::Bot::new(format!("1000000001:{secret}")).set_api_url(base.parse().unwrap());
            let error = super::Tg::new(bot).get_me().await.expect_err("nothing listens on that port");
            let shown = format!("{error} / {error:?}");
            assert!(!shown.contains(&secret), "a failed request printed the token: {shown}");
        }
    }
}

#[cfg(test)]
impl Tg {
    pub(crate) fn with_upload_limits(mut self, stall: std::time::Duration, receipt: std::time::Duration) -> Self {
        self.upload_limits = upload::Limits { stall, receipt };
        self
    }
}
