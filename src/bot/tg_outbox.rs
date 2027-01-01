
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Give up after this many attempts and park the entry.
///
/// Not infinite: a message rejected because its thread was deleted will fail
/// identically forever, and a queue that retries it every minute hides the
/// entries that could still succeed.
pub const MAX_ATTEMPTS: u32 = 10;

/// One message Telegram would not take.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutboxEntry {
    pub chat_id: i64,
    /// Forum thread, when the chat has topics.
    pub thread_id: Option<i32>,
    /// The message being answered. Dropped on retry if it no longer exists —
    /// a reply-to that has been deleted makes Telegram reject the whole send,
    /// and the text matters more than the quote.
    pub reply_to: Option<i32>,
    pub text: String,
    /// When the first attempt failed, UTC.
    pub first_failed_at: chrono::DateTime<chrono::Utc>,
    /// Retries so far. 0 when first written.
    pub attempts: u32,
    /// Why it failed last time — for the operator, never for control flow.
    pub last_error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<PathBuf>,
    /// Earliest document retry permitted by Telegram.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<chrono::DateTime<chrono::Utc>>,
    /// A restart during an upload leaves its receipt unknown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uploading: bool,
}

/// On-disk outbox under `<data_dir>/tg_outbox`.
#[derive(Clone, Debug)]
pub struct TgOutbox {
    dir: PathBuf,
}

impl TgOutbox {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("tg_outbox"),
        }
    }

    fn path_for(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// File name for an entry.
    ///
    /// Chat + thread + first-failure timestamp, so two different messages
    /// cannot collide and the directory sorts oldest-first by eye. Not the
    /// message id — the message we failed to send does not have one yet.
    fn id_for(entry: &OutboxEntry) -> String {
        format!(
            "{}-{}-{}",
            entry.chat_id,
            entry.thread_id.unwrap_or(0),
            entry.first_failed_at.timestamp_micros()
        )
    }

    /// Record a send that failed. Best-effort: an outbox that cannot be written
    /// must not take down the turn that was already failing.
    pub fn record(&self, entry: &OutboxEntry) {
        if let Err(e) = std::fs::create_dir_all(&self.dir) {
            tracing::warn!(target: "kage::bot::tg_outbox", error = %e, "cannot create outbox dir");
            return;
        }
        if self.save(&Self::id_for(entry), entry) {
            tracing::warn!(
                target: "kage::bot::tg_outbox",
                chat_id = entry.chat_id,
                chars = entry.text.chars().count(),
                "message parked for retry — Telegram would not take it"
            );
        }
    }

    /// Replace the entry atomically, including its upload checkpoint.
    ///
    /// Every write goes through here, so this is where the failure text is
    /// cleaned: see [`error_note`].
    pub(crate) fn save(&self, id: &str, entry: &OutboxEntry) -> bool {
        let path = self.path_for(id);
        let entry = OutboxEntry {
            last_error: error_note(&entry.last_error),
            ..entry.clone()
        };
        let write = || -> std::io::Result<()> {
            let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
            serde_json::to_writer_pretty(&mut tmp, &entry)?;
            tmp.persist(path)?;
            Ok(())
        };
        if let Err(error) = write() {
            tracing::warn!(%error, "could not write outbox entry");
            return false;
        }
        true
    }

    /// Park a file Telegram would not take. The retry loop sends it as a
    /// document; `text` stays empty.
    pub fn record_document(&self, chat_id: i64, thread_id: Option<i32>, path: &Path, err: &teloxide::RequestError) {
        self.record(&OutboxEntry {
            chat_id,
            thread_id,
            reply_to: None,
            text: String::new(),
            first_failed_at: chrono::Utc::now(),
            attempts: 0,
            last_error: err.to_string(),
            document: Some(path.to_path_buf()),
            retry_at: super::outbound::document_retry_at(err),
            uploading: false,
        });
    }

    /// Everything waiting, oldest failure first.
    pub fn pending(&self) -> Vec<(String, OutboxEntry)> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<(String, OutboxEntry)> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| {
                let id = e.path().file_stem()?.to_string_lossy().to_string();
                let bytes = std::fs::read(e.path()).ok()?;
                let entry: OutboxEntry = serde_json::from_slice(&bytes).ok()?;
                Some((id, entry))
            })
            .collect();
        out.sort_by_key(|(_, e)| e.first_failed_at);
        out
    }

    /// Send due entries once and checkpoint document outcomes before posting notices.
    pub(crate) async fn drain(&self, bot: &super::outbound::Tg) {
        use super::outbound::DocumentOutcome;
        use teloxide::prelude::*;
        for (id, mut entry) in self.pending() {
            if entry.retry_at.is_some_and(|at| at > chrono::Utc::now()) {
                continue;
            }
            crate::bot::tg_quota::global().acquire(entry.chat_id).await;
            let chat = ChatId(entry.chat_id);
            let thread = entry.thread_id;
            if let Some(path) = entry.document.clone() {
                if entry.uploading {
                    // A previous drain stopped between starting the upload and recording its receipt.
                    if self.clear(&id) {
                        bot.unknown_document_notice(chat, thread, &path).await;
                    }
                    continue;
                }
                entry.uploading = true;
                if !self.save(&id, &entry) {
                    continue;
                }
                match bot.send_document(chat, &path, None, thread, None).await {
                    DocumentOutcome::Delivered(_) => {
                        // Name only: the full path would put the local directory layout in the log.
                        let file = path.file_name().unwrap_or_default().to_string_lossy();
                        tracing::info!(chat_id = entry.chat_id, attempts = entry.attempts, %file, "parked file finally delivered");
                        self.clear(&id);
                    }
                    DocumentOutcome::Unknown => {
                        if self.clear(&id) {
                            bot.unknown_document_notice(chat, thread, &path).await;
                        }
                    }
                    DocumentOutcome::NotDelivered(e) => {
                        entry.retry_at = crate::bot::outbound::document_retry_at(&e);
                        let attempts = entry.attempts + 2; // original send and all drain attempts
                        if self.bump(&id, entry, &e.to_string()) {
                            bot.document_notice(chat, thread, &path, &format!("傳不出去，試了 {attempts} 次。")).await;
                        }
                    }
                }
            } else {
                let mut req = bot.send(chat, entry.text.clone());
                if let Some(tid) = thread {
                    req = req.message_thread_id(tid);
                }
                // The original reply target may have been deleted while parked.
                match req.await {
                    Ok(_) => {
                        tracing::info!(chat_id = entry.chat_id, attempts = entry.attempts, "parked message finally delivered");
                        self.clear(&id);
                    }
                    Err(e) => { self.bump(&id, entry, &e.to_string()); }
                }
            }
        }
    }

    /// Delete an entry that finally went out.
    pub fn clear(&self, id: &str) -> bool {
        match std::fs::remove_file(self.path_for(id)) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, "could not clear outbox entry");
                false
            }
        }
    }

    /// Note another failed attempt. At [`MAX_ATTEMPTS`] the entry is parked as
    /// `.failed` instead of deleted — it stops consuming retries, and it is
    /// still there to be looked at. Returns true when the entry was retired.
    pub fn bump(&self, id: &str, mut entry: OutboxEntry, error: &str) -> bool {
        entry.uploading = false;
        entry.attempts += 1;
        entry.last_error = error.chars().take(200).collect();
        if !self.save(id, &entry) {
            return false;
        }
        if entry.attempts >= MAX_ATTEMPTS {
            let path = self.path_for(id);
            let parked = path.with_extension("failed");
            if let Err(error) = std::fs::rename(&path, &parked) {
                tracing::warn!(%error, "could not retire outbox entry");
                return false;
            }
            tracing::error!(
                target: "kage::bot::tg_outbox",
                chat_id = entry.chat_id,
                attempts = entry.attempts,
                error = %entry.last_error,
                "giving up on a message after {MAX_ATTEMPTS} attempts — parked as .failed"
            );
            return true;
        }
        false
    }
}

/// The failure text as it is allowed to rest on disk.
///
/// A transport error can quote the address it was sent to, and a Telegram
/// request address carries the bot credential. The HTTP client in use today
/// already masks it, but nothing in this file depended on that. Request
/// addresses and credential-shaped runs are replaced before the text is
/// written; the words around them stay, so the operator still sees what failed.
fn error_note(error: &str) -> String {
    use std::sync::OnceLock;
    static ADDRESS: OnceLock<regex::Regex> = OnceLock::new();
    static CREDENTIAL: OnceLock<regex::Regex> = OnceLock::new();
    let address = ADDRESS.get_or_init(|| {
        regex::Regex::new(r"(?i)\b[a-z][a-z0-9+.-]*://[^\s)\]>]+").expect("address pattern")
    });
    let credential = CREDENTIAL.get_or_init(|| {
        regex::Regex::new(r"[0-9]{5,}:[A-Za-z0-9_-]{16,}").expect("credential pattern")
    });
    let note = address.replace_all(error, "[address removed]");
    credential.replace_all(&note, "[credential removed]").into_owned()
}

/// Process-wide outbox, installed once at startup.
///
/// `None` until [`install_global`] runs, so unit tests and any code path
/// without a data dir simply do not park messages rather than needing to
/// thread an `Option` through every sender.
static GLOBAL: std::sync::OnceLock<TgOutbox> = std::sync::OnceLock::new();

/// Point the global outbox at `<data_dir>/tg_outbox`. Idempotent.
pub fn install_global(data_dir: &Path) {
    let _ = GLOBAL.set(TgOutbox::new(data_dir));
}

/// The installed outbox, if there is one.
pub fn global() -> Option<&'static TgOutbox> {
    GLOBAL.get()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn entry(text: &str) -> OutboxEntry {
        OutboxEntry {
            chat_id: -1001,
            thread_id: Some(7),
            reply_to: Some(42),
            text: text.into(),
            first_failed_at: chrono::Utc::now(),
            attempts: 0,
            last_error: "RetryAfter(30)".into(),
            document: None,
            uploading: false,
            retry_at: None,
        }
    }

    #[test]
    fn a_recorded_message_survives_being_re_read() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        let e = entry("答案在這裡");
        ob.record(&e);

        let pending = ob.pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].1, e, "what comes back must be what went in");
    }

    #[test]
    fn nothing_pending_when_the_directory_does_not_exist() {
        let d = TempDir::new().unwrap();
        assert!(TgOutbox::new(d.path()).pending().is_empty());
    }

    #[test]
    fn clearing_removes_it_for_good() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        ob.record(&entry("x"));
        let id = ob.pending()[0].0.clone();
        ob.clear(&id);
        assert!(ob.pending().is_empty(), "a delivered message must not retry");
    }

    #[test]
    fn two_failures_do_not_overwrite_each_other() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        let mut a = entry("第一則");
        let mut b = entry("第二則");
        a.first_failed_at = chrono::Utc::now();
        b.first_failed_at = a.first_failed_at + chrono::Duration::microseconds(1);
        ob.record(&a);
        ob.record(&b);
        assert_eq!(ob.pending().len(), 2, "two messages, two files");
    }

    #[test]
    fn pending_comes_back_oldest_first() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        let mut old = entry("先失敗的");
        let mut new = entry("後失敗的");
        old.first_failed_at = chrono::Utc::now() - chrono::Duration::minutes(5);
        new.first_failed_at = chrono::Utc::now();
        ob.record(&new);
        ob.record(&old);
        let p = ob.pending();
        assert_eq!(p[0].1.text, "先失敗的", "順序要照失敗時間，不是檔名");
    }

    #[test]
    fn an_entry_is_parked_rather_than_retried_forever() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        let mut e = entry("永遠送不出去的");
        e.attempts = MAX_ATTEMPTS - 1;
        ob.record(&e);
        let id = ob.pending()[0].0.clone();
        ob.bump(&id, e, "Bad Request: message thread not found");

        assert!(
            ob.pending().is_empty(),
            "到達上限的要停止重試，否則它會一直擋在隊伍前面"
        );
        let parked: Vec<_> = std::fs::read_dir(d.path().join("tg_outbox"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "failed"))
            .collect();
        assert_eq!(parked.len(), 1, "停止重試不等於刪掉——要留著給人看");
    }

    #[test]
    fn a_bumped_entry_keeps_the_reason_and_counts_up() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        let e = entry("再試一次");
        ob.record(&e);
        let id = ob.pending()[0].0.clone();
        ob.bump(&id, e, "RetryAfter(30)");

        let after = &ob.pending()[0].1;
        assert_eq!(after.attempts, 1);
        assert!(after.last_error.contains("RetryAfter"));
    }

    #[test]
    fn the_sender_actually_parks_what_it_could_not_send() {
        let src = include_str!("tg_sender.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];

        let send_fn = body
            .find("async fn send_message_with_retry")
            .expect("唯一的送出點應存在");
        let tail = &body[send_fn..];
        let end = tail.find("\n    /// ").unwrap_or(tail.len());
        let send_body = &tail[..end];

        assert!(
            send_body.contains("Self::park("),
            "送失敗要落檔，否則那則訊息就這樣消失"
        );
        assert!(
            send_body.contains("tg_quota::global().acquire("),
            "送出前要先過配額，否則 429 是遲早的事"
        );
        let quota = send_body.find("tg_quota::global().acquire(").unwrap();
        let send = send_body
            .find(".send(")
            .expect("重送也要走 Tg 的送出方法，否則它就是下一個漏掉替換的路徑");
        assert!(quota < send, "配額要擋在送出之前，送完再擋沒有意義");
    }

    /// 呼叫端守衛：有人要真的把 outbox 掃出來重送，而且要過同一道配額。
    #[test]
    fn something_actually_retries_the_outbox() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            body.contains("tg_outbox::install_global("),
            "outbox 要在啟動時安裝，否則 park 全部靜默 no-op"
        );
        assert!(body.contains(&["outbox.", "drain(&ob_bot).await"].concat()));
        let src = include_str!("tg_outbox.rs");
        let production = src.split(&["#[cfg", "(test)]"].concat()).next().unwrap();
        let drain = &production[production.find("async fn drain(").unwrap()..];
        let pending = drain.find(&["self.", "pending()"].concat()).unwrap();
        let quota = drain.find(&["tg_quota::global()", ".acquire("].concat()).unwrap();
        let send = drain.find(&[".send_", "document("].concat()).unwrap();
        assert!(pending < quota && quota < send);
    }

    #[test]
    fn a_parked_file_survives_being_re_read() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        ob.record_document(-1001, Some(7), std::path::Path::new("/tmp/報告.html"), &std::io::Error::other("timed out").into());

        let pending = ob.pending();
        assert_eq!(pending.len(), 1, "送不出去的檔案要落檔，不是只寫一行 warn");
        let e = &pending[0].1;
        assert_eq!(e.document.as_deref(), Some(std::path::Path::new("/tmp/報告.html")));
        assert_eq!((e.chat_id, e.thread_id), (-1001, Some(7)));
        assert!(e.last_error.contains("timed out"));
    }

    /// 部署當下 tg_outbox/ 裡可能還躺著舊格式（沒有 document 欄）的訊息，
    /// 讀不回來就等於升級時把它們丟了。
    #[test]
    fn an_entry_from_before_files_could_be_parked_still_reads() {
        let d = TempDir::new().unwrap();
        let dir = d.path().join("tg_outbox");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("old.json"),
            r#"{"chat_id":-1,"thread_id":null,"reply_to":null,"text":"舊的",
"first_failed_at":"2026-10-27T15:00:25Z","attempts":0,"last_error":"x"}"#
                .as_bytes(),
        )
        .unwrap();
        let p = TgOutbox::new(d.path()).pending();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].1.document, None, "舊訊息是文字，不是檔案");
    }

    /// 呼叫端守衛：重送迴圈要認得檔案，否則排進去的檔案會被當成空字串送出。
    #[test]
    fn the_outbox_retry_sends_parked_files_as_documents() {
        let src = include_str!("tg_outbox.rs");
        let body = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len())];
        let start = body.find(&["self.", "pending()"].concat()).expect("outbox drain");

        let tail = &body[start..];
        let end = tail.find(&["parked message ", "finally delivered"].concat()).unwrap_or(tail.len());
        let loop_body = &tail[..end];
        assert!(
            loop_body.contains(&["entry.", "document"].concat()),
            "重送時要看這筆是不是檔案"
        );
        assert!(
            loop_body.contains(&[".send_", "document("].concat()),
            "檔案要用 send_document 重送"
        );
    }

    /// A parked file that finally goes out leaves the same trace a parked message does.
    #[test]
    fn the_outbox_retry_logs_a_parked_file_that_finally_went_out() {
        let src = include_str!("tg_outbox.rs");
        let production = src.split(&["#[cfg", "(test)]"].concat()).next().unwrap();
        let code: String = production
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let drain = &code[code.find(&["async fn ", "drain("].concat()).expect("outbox drain")..];
        let arm = drain
            .find(&["DocumentOutcome::", "Delivered(_) =>"].concat())
            .expect("the retry handles a delivered file");
        let tail = &drain[arm..];
        let end = tail
            .find(&["DocumentOutcome::", "Unknown =>"].concat())
            .expect("the next outcome follows");
        let delivered = &tail[..end];

        let log = delivered
            .find(&["tracing::", "info!("].concat())
            .expect("補送成功的檔案要記一行，否則事後查不到它有沒有送到");
        let statement = &delivered[log..];
        let statement = &statement[..statement.find(");").unwrap_or(statement.len())];
        assert!(
            statement.contains(&["parked file ", "finally delivered"].concat()),
            "紀錄要說得出這是補送成功的檔案"
        );
        assert!(
            statement.contains(&["chat_id = ", "entry.chat_id"].concat()),
            "紀錄要帶 chat_id"
        );
        assert!(
            statement.contains(&["attempts = ", "entry.attempts"].concat()),
            "紀錄要帶試了幾次"
        );
        assert!(
            delivered.contains(&[".file_", "name()"].concat()),
            "只記檔名"
        );
        assert!(
            !statement.contains(&["path", ".display()"].concat()) && !statement.contains(&["?", "path"].concat()),
            "不記完整路徑"
        );
        assert!(
            delivered.contains(&["self.", "clear(&id)"].concat()),
            "記完仍要把這筆清掉，否則會再送一次"
        );
    }

    /// A request address carrying a credential-shaped value, assembled at run time.
    fn address_with_credential() -> (String, String) {
        let credential = format!("{}:{}", 7_000_000_001_u64, "k".repeat(35));
        (format!("https://api.example.invalid/bot{credential}/sendMessage"), credential)
    }

    /// Everything the outbox has on disk, whatever the file extension.
    fn stored(d: &TempDir) -> String {
        let mut all = String::new();
        for file in std::fs::read_dir(d.path().join("tg_outbox")).unwrap() {
            all.push_str(&std::fs::read_to_string(file.unwrap().path()).unwrap());
        }
        all
    }

    #[test]
    fn the_first_write_keeps_the_failure_but_not_the_request_address() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        let (address, credential) = address_with_credential();
        let mut e = entry("x");
        e.last_error = format!("A network error: error sending request for url ({address}): connection refused");
        ob.record(&e);

        let stored = stored(&d);
        assert!(!stored.contains(&credential), "a credential must not reach the outbox");
        assert!(!stored.contains("https://"), "the request address is dropped whole");
        assert!(stored.contains("A network error"), "the failure category stays readable");
        assert!(stored.contains("connection refused"), "so does the cause after the address");
    }

    #[test]
    fn a_retry_update_keeps_the_failure_but_not_the_request_address() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        let (address, credential) = address_with_credential();
        let e = entry("x");
        ob.record(&e);
        let id = ob.pending()[0].0.clone();
        ob.bump(&id, e, &format!("error sending request for url ({address}): timed out"));

        let stored = stored(&d);
        assert!(!stored.contains(&credential), "a credential must not reach the outbox");
        assert!(!stored.contains("https://"), "the request address is dropped whole");
        assert!(stored.contains("timed out"), "the cause stays readable");
        assert_eq!(ob.pending()[0].1.attempts, 1);
    }

    #[test]
    fn a_retired_entry_holds_no_request_address_either() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        let (address, credential) = address_with_credential();
        let mut e = entry("x");
        e.attempts = MAX_ATTEMPTS - 1;
        ob.record(&e);
        let id = ob.pending()[0].0.clone();
        assert!(ob.bump(&id, e, &format!("error sending request for url ({address})")));

        let stored = stored(&d);
        assert!(stored.contains("\"attempts\": 10"), "the retired file is the one being read");
        assert!(!stored.contains(&credential));
    }

    #[test]
    fn a_credential_outside_an_address_is_dropped_too() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        let (_, credential) = address_with_credential();
        let mut e = entry("x");
        e.last_error = format!("rejected bot{credential} (Unauthorized)");
        ob.record(&e);

        let stored = stored(&d);
        assert!(!stored.contains(&credential));
        assert!(stored.contains("Unauthorized"));
    }

    #[test]
    fn an_ordinary_failure_is_stored_unchanged() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        let mut e = entry("x");
        e.last_error = "Bad Request: message thread not found (retry after 30s, 12:00:05)".into();
        ob.record(&e);
        assert_eq!(ob.pending()[0].1.last_error, e.last_error);
    }

    /// The real client against a closed local port: whatever its failure text
    /// looks like, the credential it was built with must not reach the outbox.
    #[tokio::test]
    async fn a_failed_request_from_the_real_client_leaves_no_credential_on_disk() {
        use teloxide::prelude::*;
        let (_, credential) = address_with_credential();
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let bot = teloxide::Bot::new(credential.clone())
            .set_api_url(format!("http://127.0.0.1:{closed}").parse().unwrap());
        let error = bot.send_message(ChatId(1), "x").await.expect_err("nothing listens there");

        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        let mut e = entry("x");
        e.last_error = error.to_string();
        ob.record(&e);
        let id = ob.pending()[0].0.clone();
        ob.bump(&id, e, &error.to_string());

        let stored = stored(&d);
        assert!(!stored.contains(&credential), "a credential must not reach the outbox");
        assert!(!stored.contains("k".repeat(12).as_str()), "not even part of it");
    }

    #[test]
    fn a_corrupt_file_is_skipped_not_fatal() {
        let d = TempDir::new().unwrap();
        let ob = TgOutbox::new(d.path());
        ob.record(&entry("好的那則"));
        std::fs::write(d.path().join("tg_outbox").join("broken.json"), b"{{{").unwrap();
        assert_eq!(ob.pending().len(), 1, "壞掉一個不該讓其他的也送不出去");
    }
}
