//!    split at paragraph (`\n\n`) > line (`\n`) > sentence
//!    (`。！？!?.`) > char count. Never split mid-codeblock if we
//!    can help it (we can't always, but try).
//! 4. **HTML attachment fallback** — texts longer than
//!    [`MAX_CHUNKED_CHARS`] (default 8000) cost the user too much
//!    scrolling. Surface as a one-line stub + `.html` document.
//! 5. **Continuation tag** — chunk N of M includes a short marker
//!    `<tag> (N/M)` so the reader can tell which agent/source the
//!    chunk belongs to, even when other threads interleave.
//!
//! ## Design — single struct, no global state
//!
//! [`TgSender`] holds the `teloxide::Bot` and per-send rate-limit
//! state is local to the call (no cross-call coordination — different
//! agents replying in parallel to different threads don't gate each
//! other). Call sites pass a [`SendTarget`] (chat + thread + optional
//! reply_to) plus the content. Return is [`SendOutcome`] so callers
//! can log what actually happened.

use std::sync::Arc;
use std::time::Duration;

use teloxide::prelude::*;
use teloxide::types::{ChatId, MessageId};

pub const SPLIT_MARKER: &str = "[KAGE_SPLIT]";

pub fn split_break_head(line: &str) -> Option<&str> {
    line.trim_end_matches(['\r', '\n'])
        .trim_end()
        .strip_suffix(SPLIT_MARKER)
}

/// Split `body` at [`SPLIT_MARKER`] lines, dropping the markers.
///
/// Returns exactly one segment when no marker is present, so every existing
/// caller keeps its current behaviour byte-for-byte. Empty segments (marker at
/// the very start, or two markers in a row) are dropped rather than sent as
/// blank messages. A body that is *only* markers yields an empty vec — callers
/// must treat that as "nothing to split" and fall back to the raw body.
pub fn split_on_marker(body: &str) -> Vec<String> {
    if !body.contains(SPLIT_MARKER) {
        return vec![body.to_string()];
    }
    body.lines()
        // What counts as a break is decided in one place — see
        // `split_break_head`. Text glued in front of the marker stays in the
        // segment it closes; a marker mentioned mid-sentence is not a break.
        .fold(vec![String::new()], |mut acc, line| {
            let head = split_break_head(line);
            let text = head.unwrap_or(line);
            if head.is_none() || !text.trim().is_empty() {
                let cur = acc.last_mut().expect("fold seeds one segment");
                if !cur.is_empty() {
                    cur.push('\n');
                }
                cur.push_str(text);
            }
            if head.is_some() {
                acc.push(String::new());
            }
            acc
        })
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub const TELEGRAM_MAX_MESSAGE_CHARS: usize = 4096;

pub const MAX_CHARS_PER_MSG: usize = 3600;

/// How many messages we send back-to-back before pausing.
pub const BURST_LIMIT: usize = 2;

pub const BURST_PAUSE: Duration = Duration::from_secs(5);

pub const MAX_CHUNKED_CHARS: usize = 10800;

/// When TG returns `RetryAfter(d)`, we sleep `d` and retry the same
/// chunk once. Cap the retries per chunk so a misbehaving TG side
/// doesn't deadlock the broadcast.
const MAX_RETRY_AFTER_ATTEMPTS: usize = 3;
/// Hard ceiling on a single `RetryAfter` sleep — guards against TG
/// returning a bogus 600s+ value that would freeze the dispatch.
const MAX_RETRY_AFTER_WAIT: Duration = Duration::from_secs(60);

/// Where to deliver a TG message — chat + optional forum thread +
/// optional reply-quote anchor.
#[derive(Clone, Debug)]
pub struct SendTarget {
    pub chat_id: ChatId,
    /// Forum supergroup thread id, when targeting a topic. `None` =
    /// general / DM.
    pub thread_id: Option<i32>,
    /// When replying to a specific message (e.g. an admin command),
    /// thread the new message under it. Optional.
    pub reply_to: Option<MessageId>,
}

/// What the send actually produced. Useful for logs + tests + the
/// per-agent broadcast outcome state machine.
#[derive(Debug)]
pub enum SendOutcome {
    /// Single inline message went out.
    Single(MessageId),
    /// Multi-message chunked send. `ids` is the per-chunk message ids
    /// in order.
    Chunked { ids: Vec<MessageId> },
    /// Stub message + HTML document. Caller-supplied HTML content was
    /// written to a temp file and attached.
    Document {
        stub_msg_id: MessageId,
        doc_msg_id: MessageId,
        doc_path: std::path::PathBuf,
    },
}

impl SendOutcome {
    pub fn message_ids(&self) -> Vec<i32> {
        match self {
            SendOutcome::Single(id) => vec![id.0],
            SendOutcome::Chunked { ids } => ids.iter().map(|m| m.0).collect(),
            SendOutcome::Document { stub_msg_id, doc_msg_id, doc_path: _ } => {
                vec![stub_msg_id.0, doc_msg_id.0]
            }
        }
    }
}

/// Send-side failures. Wraps teloxide errors with context about which
/// phase failed (single send vs split chunk N vs document upload).
#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("send_message failed: {0}")]
    SendMessage(#[from] teloxide::RequestError),
    #[error("chunk {chunk_idx}/{total_chunks} send_message failed: {source}")]
    ChunkedSend {
        chunk_idx: usize,
        total_chunks: usize,
        #[source]
        source: teloxide::RequestError,
    },
    #[error("temp dir create failed: {0}")]
    TempDir(std::io::Error),
    #[error("temp file write failed: {0}")]
    TempWrite(std::io::Error),
    #[error("send_document failed: {0}")]
    SendDocument(teloxide::RequestError),
    #[error("document receipt unknown")]
    UnknownDocument,
    /// Content total length exceeded [`MAX_CHUNKED_CHARS`] — caller
    /// should call [`TgSender::send_html_document`] with their own
    /// rendered HTML instead.
    #[error("text too long for chunked send: {chars} chars > {limit}")]
    TooLongForChunked { chars: usize, limit: usize },
    /// Header + cont_tag eat so much of the per-message budget that
    /// there's no useful room left for the body. Caller should
    /// shorten the labels or use a document attachment.
    #[error("header or cont_tag too long: first_room={first_room}, cont_room={cont_room}")]
    LabelsTooLong { first_room: usize, cont_room: usize },
}

tokio::task_local! {
    /// Set around a send whose caller posts the message again itself.
    static CALLER_REPEATS: ();
}

/// Run `send` with the retry queue left out: text Telegram will not take
/// inside it comes back as the send's error and is not queued. For a caller
/// that posts its message again itself until it has gone out, where a queued
/// copy would arrive on top of the repeat. Sends started in another task are
/// not covered.
pub async fn without_retry_queue<F: std::future::Future>(send: F) -> F::Output {
    CALLER_REPEATS.scope((), send).await
}

/// Whether this code runs inside [`without_retry_queue`].
pub fn retry_queue_left_out() -> bool {
    CALLER_REPEATS.try_with(|_| ()).is_ok()
}

/// One TG sender, shared by every handler that emits text to TG. Cheap
/// to clone (the `Bot` it wraps is `Arc`-backed by teloxide).
#[derive(Clone)]
pub struct TgSender {
    bot: Arc<crate::bot::outbound::Tg>,
}

impl TgSender {
    /// Build a sender. The `bot` handle is `Arc`-wrapped internally
    /// so multiple handlers can clone the sender cheaply.
    pub fn new(bot: crate::bot::outbound::Tg) -> Self {
        Self {
            bot: Arc::new(bot),
        }
    }

    /// Send `text` as a single message, no splitting. Use when the
    /// caller knows the content is short (e.g. error stubs, admin
    /// command echoes). For potentially long content, prefer
    /// [`Self::send_long`].
    pub async fn send_single(
        &self,
        target: &SendTarget,
        text: &str,
    ) -> Result<SendOutcome, SendError> {
        self.send_single_with_keyboard(target, text, None).await
    }

    /// Like [`Self::send_single`] but lets the caller attach an
    /// inline keyboard. Used by handlers that pair a short status
    /// message with a "view details" button (e.g. the broadcast
    /// error stubs that link to the HTML viewer).
    pub async fn send_single_with_keyboard(
        &self,
        target: &SendTarget,
        text: &str,
        keyboard: Option<teloxide::types::InlineKeyboardMarkup>,
    ) -> Result<SendOutcome, SendError> {
        let msg = self
            .send_message_with_retry(
                target.chat_id,
                text.to_string(),
                target.thread_id,
                target.reply_to,
                keyboard,
            )
            .await?;
        Ok(SendOutcome::Single(msg.id))
    }

    /// Inner send-with-retry primitive. Reconstructs the request on
    /// every attempt because teloxide builders are consume-on-await.
    /// Honors TG's `RetryAfter(d)` response by sleeping `d` (capped
    /// by [`MAX_RETRY_AFTER_WAIT`]) and retrying up to
    /// [`MAX_RETRY_AFTER_ATTEMPTS`] times. All other errors bubble up
    /// immediately.
    async fn send_message_with_retry(
        &self,
        chat_id: ChatId,
        text: String,
        thread_id: Option<i32>,
        reply_to: Option<MessageId>,
        keyboard: Option<teloxide::types::InlineKeyboardMarkup>,
    ) -> Result<teloxide::types::Message, teloxide::RequestError> {
        for attempt in 0..MAX_RETRY_AFTER_ATTEMPTS {
            crate::bot::tg_quota::global().acquire(chat_id.0).await;
            // `outbound::msg` has already run the outbound checks and set
            // parse mode; nothing here needs to know they happened.
            let mut req = self.bot.send(chat_id, text.clone());
            if let Some(rid) = reply_to {
                req = req.reply_to_message_id(rid);
            }
            if let Some(tid) = thread_id {
                req = req.message_thread_id(tid);
            }
            if let Some(kb) = keyboard.clone() {
                req = req.reply_markup(kb);
            }
            match req.await {
                Ok(m) => return Ok(m),
                Err(teloxide::RequestError::RetryAfter(d))
                    if attempt + 1 < MAX_RETRY_AFTER_ATTEMPTS =>
                {
                    let wait = d.min(MAX_RETRY_AFTER_WAIT);
                    tracing::warn!(
                        target: "kage::bot::tg_sender",
                        attempt = attempt + 1,
                        wait_secs = wait.as_secs(),
                        chat_id = chat_id.0,
                        "TG RetryAfter — sleeping then retrying chunk send"
                    );
                    tokio::time::sleep(wait).await;
                }
                Err(e) => {
                    if e.to_string().contains("can't parse entities") {
                        tracing::warn!(
                            target: "kage::bot::tg_sender",
                            chat_id = chat_id.0,
                            err = %e,
                            "TG rejected rendered HTML — resending as plain text"
                        );
                        let mut plain = self.bot.send_plain(chat_id, text.clone());
                        if let Some(rid) = reply_to {
                            plain = plain.reply_to_message_id(rid);
                        }
                        if let Some(tid) = thread_id {
                            plain = plain.message_thread_id(tid);
                        }
                        if let Some(kb) = keyboard.clone() {
                            plain = plain.reply_markup(kb);
                        }
                        if let Ok(m) = plain.await {
                            return Ok(m);
                        }
                    }
                    Self::park(chat_id, thread_id, reply_to, &text, &e.to_string());
                    return Err(e);
                }
            }
        }
        // The final attempt's RetryAfter fails the guard above and falls to
        // the `Err(e)` arm, which parks and returns. Nothing reaches here.
        unreachable!("loop returns or sleeps; final iteration always returns")
    }

    /// Hand a send Telegram would not take to the on-disk outbox.
    ///
    /// Best-effort and never propagates: the caller is already returning an
    /// error, and an outbox that cannot be written must not make that worse.
    /// Inside [`without_retry_queue`] nothing is queued.
    fn park(
        chat_id: ChatId,
        thread_id: Option<i32>,
        reply_to: Option<MessageId>,
        text: &str,
        err: &str,
    ) {
        if retry_queue_left_out() {
            return;
        }
        let Some(outbox) = crate::bot::tg_outbox::global() else {
            return;
        };
        outbox.record(&crate::bot::tg_outbox::OutboxEntry {
            chat_id: chat_id.0,
            thread_id,
            reply_to: reply_to.map(|m| m.0),
            text: text.to_string(),
            first_failed_at: chrono::Utc::now(),
            attempts: 0,
            last_error: err.to_string(),
            document: None,
            retry_at: None,
            uploading: false,
        });
    }

    /// Send `body` (a potentially long string), applying the kage
    /// TG rules. `header_first` is glued to the top of the first
    /// chunk verbatim (e.g. `[agent#gpt-5/medium/L3]`). `cont_tag`
    /// is a short label included on each continuation chunk as
    /// `<cont_tag> (2/N)` etc so readers can tell which source the
    /// chunk belongs to when threads interleave.
    ///
    /// Returns:
    /// - [`SendOutcome::Single`] when total fits one message
    /// - [`SendOutcome::Chunked`] when split between [`MAX_CHARS_PER_MSG`]
    ///   and [`MAX_CHUNKED_CHARS`]
    /// - `Err(SendError)` when above [`MAX_CHUNKED_CHARS`] — caller
    ///   should switch to [`Self::send_html_document`] (we return an
    ///   explicit error instead of silently picking, so the caller
    ///   provides the HTML it wants to attach).
    pub async fn send_long(
        &self,
        target: &SendTarget,
        header_first: &str,
        cont_tag: &str,
        body: &str,
    ) -> Result<SendOutcome, SendError> {
        let segments = split_on_marker(body);
        // A single trailing marker is the common model slip. It yields ONE
        // segment, so the multi-segment path below doesn't fire — but the raw
        // `body` still carries the literal marker text. Send the stripped
        // segment instead, otherwise "[KAGE_SPLIT]" ships to TG verbatim.
        if segments.len() == 1 && body.contains(SPLIT_MARKER) {
            return self
                .send_long_unsegmented(target, header_first, cont_tag, &segments[0])
                .await;
        }
        if segments.len() > 1 {
            let total_chars = segments.iter().map(|s| s.chars().count()).sum::<usize>()
                + if header_first.is_empty() {
                    0
                } else {
                    header_first.chars().count() + 1
                };
            if total_chars > MAX_CHUNKED_CHARS {
                return Err(SendError::TooLongForChunked {
                    chars: total_chars,
                    limit: MAX_CHUNKED_CHARS,
                });
            }
            let mut ids = Vec::with_capacity(segments.len());
            for (idx, seg) in segments.iter().enumerate() {
                // Pace the burst exactly like the chunked path does — mobile
                // clients drop notifications when messages arrive too fast.
                if idx > 0 && idx % BURST_LIMIT == 0 {
                    tokio::time::sleep(BURST_PAUSE).await;
                }
                let head = if idx == 0 { header_first } else { "" };
                match self.send_long_unsegmented(target, head, cont_tag, seg).await? {
                    SendOutcome::Single(id) => ids.push(id),
                    SendOutcome::Chunked { ids: mut more } => ids.append(&mut more),
                    // send_long_unsegmented never returns Document.
                    SendOutcome::Document { stub_msg_id, .. } => ids.push(stub_msg_id),
                }
            }
            return Ok(SendOutcome::Chunked { ids });
        }

        self.send_long_unsegmented(target, header_first, cont_tag, body)
            .await
    }

    /// [`Self::send_long`] without the [`SPLIT_MARKER`] pass — the original
    /// length-driven behaviour. Split out so the segmented path can reuse it
    /// per segment instead of duplicating the chunking arithmetic.
    async fn send_long_unsegmented(
        &self,
        target: &SendTarget,
        header_first: &str,
        cont_tag: &str,
        body: &str,
    ) -> Result<SendOutcome, SendError> {
        // Build the full first-message text — header on its own line,
        // then body. Counts that for total-length decision.
        let total = if header_first.is_empty() {
            body.to_string()
        } else {
            format!("{}\n{}", header_first, body)
        };
        let total_chars = total.chars().count();

        if total_chars <= MAX_CHARS_PER_MSG {
            return self.send_single(target, &total).await;
        }

        // Above MAX_CHUNKED_CHARS the caller should HTML-attach.
        // We hard-error here (instead of falling back silently) so the
        // caller renders the HTML they want with their own template.
        if total_chars > MAX_CHUNKED_CHARS {
            return Err(SendError::TooLongForChunked {
                chars: total_chars,
                limit: MAX_CHUNKED_CHARS,
            });
        }

        // Split body into chunks. The FIRST chunk's room is reduced
        // by the header length so chunk[0] = header + body[..N] fits
        // in MAX_CHARS_PER_MSG. Continuation chunks reserve room for
        // their `(i/N)` marker.
        let header_overhead = if header_first.is_empty() {
            0
        } else {
            header_first.chars().count() + 1 // +1 for the joining "\n"
        };
        let first_room = MAX_CHARS_PER_MSG.saturating_sub(header_overhead);
        let cont_overhead = cont_tag.chars().count() + 7; // "<tag> (NN/NN)\n"
        let cont_room = MAX_CHARS_PER_MSG.saturating_sub(cont_overhead);
        if first_room < 100 || cont_room < 100 {
            // Header / cont_tag eats most of the budget — bail.
            return Err(SendError::LabelsTooLong {
                first_room,
                cont_room,
            });
        }

        let chunks = split_text(body, first_room, cont_room);
        let total_chunks = chunks.len();
        let mut ids = Vec::with_capacity(total_chunks);
        let mut burst_count = 0usize;

        for (idx, chunk) in chunks.iter().enumerate() {
            // Rate-limit: every BURST_LIMIT messages, pause BURST_PAUSE.
            if burst_count >= BURST_LIMIT {
                tokio::time::sleep(BURST_PAUSE).await;
                burst_count = 0;
            }

            let text = if idx == 0 {
                if header_first.is_empty() {
                    chunk.clone()
                } else {
                    format!("{}\n{}", header_first, chunk)
                }
            } else {
                format!("{} ({}/{})\n{}", cont_tag, idx + 1, total_chunks, chunk)
            };

            // Only the first chunk replies to the original anchor —
            // continuation chunks should appear as flat follow-ups so
            // the conversation reads naturally.
            let reply_to = if idx == 0 { target.reply_to } else { None };
            let msg = self
                .send_message_with_retry(
                    target.chat_id,
                    text,
                    target.thread_id,
                    reply_to,
                    None,
                )
                .await
                .map_err(|e| SendError::ChunkedSend {
                    chunk_idx: idx + 1,
                    total_chunks,
                    source: e,
                })?;
            ids.push(msg.id);
            burst_count += 1;
        }

        Ok(SendOutcome::Chunked { ids })
    }

    /// Caller-supplied HTML goes in a temp file + uploaded as a
    /// document attachment. The stub message is the short inline
    /// summary (e.g. "[agent] reply too long, see HTML ↓"). Both end
    /// up in the same thread.
    pub async fn send_html_document(
        &self,
        target: &SendTarget,
        stub_text: &str,
        html: &str,
        filename: &str,
    ) -> Result<SendOutcome, SendError> {
        // 1) Stub — goes through the retry-after-aware path so a
        // TG flood-control 429 during the stub send doesn't stall
        // the broadcast.
        let stub = self
            .send_message_with_retry(
                target.chat_id,
                stub_text.to_string(),
                target.thread_id,
                target.reply_to,
                None,
            )
            .await?;

        // 2) Write HTML to temp file.
        let dir = std::env::temp_dir().join("kage-tg-attachments");
        std::fs::create_dir_all(&dir).map_err(SendError::TempDir)?;
        let path = dir.join(filename);
        std::fs::write(&path, html.as_bytes()).map_err(SendError::TempWrite)?;

        // 3) Upload as document, threaded to the same forum topic.
        use super::outbound::DocumentOutcome;
        let doc = match self.bot.send_document(target.chat_id, &path, None, target.thread_id, None).await {
            DocumentOutcome::Delivered(message) => message,
            DocumentOutcome::NotDelivered(e) => return Err(SendError::SendDocument(e)),
            DocumentOutcome::Unknown => {
                self.bot.unknown_document_notice(target.chat_id, target.thread_id, &path).await;
                return Err(SendError::UnknownDocument);
            }
        };

        Ok(SendOutcome::Document {
            stub_msg_id: stub.id,
            doc_msg_id: doc.id,
            doc_path: path,
        })
    }
}

/// Split `body` into chunks where:
/// - chunks[0] fits in `first_room` chars
/// - all others fit in `cont_room` chars
///
/// Splits prefer natural boundaries — paragraph break, then line
/// break, then sentence terminator, then hard char count. The output
/// is always reassemblable: concatenating chunks reconstructs the
/// body verbatim (we don't add or drop characters, only split on
/// existing boundaries; the chunk boundaries themselves consume the
/// blank-line or whitespace that's already in the source).
pub fn split_text(body: &str, first_room: usize, cont_room: usize) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut room = first_room;

    // Walk by paragraph (double-newline separated). If a paragraph
    // doesn't fit, walk it by line. If a line doesn't fit, walk it
    // by sentence. If a sentence doesn't fit, hard-split by char.
    let mut paras = body.split("\n\n").peekable();
    while let Some(para) = paras.next() {
        let para_with_sep = if paras.peek().is_some() {
            format!("{para}\n\n")
        } else {
            para.to_string()
        };
        let para_len = para_with_sep.chars().count();

        if para_len <= room.saturating_sub(current.chars().count()) {
            current.push_str(&para_with_sep);
            continue;
        }

        // Paragraph doesn't fit in current room. Flush current if
        // non-empty, start a new chunk.
        if !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            room = cont_room;
        }

        // Now try to fit the whole paragraph in a fresh chunk.
        if para_len <= room {
            current.push_str(&para_with_sep);
            continue;
        }

        // Paragraph itself bigger than one chunk — split by lines.
        for line in para_with_sep.split_inclusive('\n') {
            let line_len = line.chars().count();
            if line_len <= room.saturating_sub(current.chars().count()) {
                current.push_str(line);
                continue;
            }
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
                room = cont_room;
            }
            if line_len <= room {
                current.push_str(line);
                continue;
            }
            // Line too big — split by sentence terminator (zh + en).
            for s in split_sentences(line) {
                let s_len = s.chars().count();
                if s_len <= room.saturating_sub(current.chars().count()) {
                    current.push_str(&s);
                    continue;
                }
                if !current.is_empty() {
                    chunks.push(std::mem::take(&mut current));
                    room = cont_room;
                }
                if s_len <= room {
                    current.push_str(&s);
                    continue;
                }
                // Sentence too big — hard char split.
                for piece in hard_chunk(&s, room) {
                    if !current.is_empty() {
                        chunks.push(std::mem::take(&mut current));
                        room = cont_room;
                    }
                    current.push_str(&piece);
                }
            }
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Room reserved in each numbered piece for the `(2/3)\n` counter.
const COUNTER_RESERVE: usize = 12;

/// `text` as messages of at most `max` chars.
///
/// One message, unchanged, when it already fits. Otherwise split at natural
/// boundaries by [`split_text`], each piece headed `(N/M)` so the reader knows
/// more is coming.
pub fn split_numbered(text: &str, max: usize) -> Vec<String> {
    if text.chars().count() <= max {
        return vec![text.to_string()];
    }
    let room = max.saturating_sub(COUNTER_RESERVE);
    let parts = split_text(text, room, room);
    let total = parts.len();
    parts
        .into_iter()
        .enumerate()
        .map(|(i, body)| format!("({}/{})\n{}", i + 1, total, body))
        .collect()
}

/// Split `s` at sentence-terminator characters, keeping the
/// terminator attached to the preceding sentence. Recognizes both
/// CJK punctuation (。！？) and ASCII (.!?). The returned pieces
/// concatenate back to `s` exactly.
fn split_sentences(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    for c in s.chars() {
        buf.push(c);
        if matches!(c, '。' | '！' | '？' | '.' | '!' | '?') {
            out.push(std::mem::take(&mut buf));
        }
    }
    if !buf.is_empty() {
        out.push(buf);
    }
    out
}

/// Last-resort hard split — slice `s` into pieces of at most `max`
/// chars each. Pure char count, no boundary preference.
fn hard_chunk(s: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;
    for c in s.chars() {
        if current_len >= max {
            out.push(std::mem::take(&mut current));
            current_len = 0;
        }
        current.push(c);
        current_len += 1;
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

#[cfg(test)]
mod tests {

    /// park 是文字送失敗時唯一的落檔點；換成空函式時原本沒有任何測試會紅
    /// （cargo-mutants 10/30 指出）。這裡走真的全域 outbox 驗它真的寫進去。
    #[test]
    fn park_really_puts_the_message_in_the_outbox() {
        let dir = std::env::temp_dir().join(format!("kage-park-test-{}", std::process::id()));
        crate::bot::tg_outbox::install_global(&dir);
        let text = format!("park 測試 {}", std::process::id());
        TgSender::park(ChatId(-9), Some(3), None, &text, "timed out");
        let outbox = crate::bot::tg_outbox::global().expect("剛裝好");
        let hit = outbox
            .pending()
            .into_iter()
            .find(|(_, e)| e.text == text)
            .expect("送不出去的文字要落檔");
        assert_eq!((hit.1.chat_id, hit.1.thread_id, hit.1.document.clone()), (-9, Some(3), None));
        outbox.clear(&hit.0);
    }

    /// A send that fails is handed to the retry queue, unless its caller
    /// posts the message again itself.
    #[tokio::test]
    async fn a_failed_send_is_queued_unless_the_caller_repeats_it_itself() {
        let dir = std::env::temp_dir().join(format!("kage-park-test-{}", std::process::id()));
        crate::bot::tg_outbox::install_global(&dir);
        let outbox = crate::bot::tg_outbox::global().expect("installed");
        let queued = |needle: &str| -> Vec<String> {
            outbox.pending().into_iter().filter(|(_, e)| e.text.contains(needle)).map(|(id, _)| id).collect()
        };
        // Nobody answers there, so every send fails.
        let bot = teloxide::Bot::new("123:isolated-test").set_api_url("http://127.0.0.1:9".parse().unwrap());
        let sender = TgSender::new(crate::bot::outbound::Tg::new(bot));
        // A chat of its own: the send quota is counted per chat.
        let target = SendTarget { chat_id: ChatId(-100_457_002), thread_id: Some(3), reply_to: None };
        let own = format!("caller-repeats {}", std::process::id());
        assert!(without_retry_queue(sender.send_long(&target, "", "", &own)).await.is_err());
        assert!(queued(&own).is_empty(), "the caller posts it again itself; nothing is queued");
        let shared = format!("queue-repeats {}", std::process::id());
        assert!(sender.send_long(&target, "", "", &shared).await.is_err());
        let ids = queued(&shared);
        assert_eq!(ids.len(), 1, "an ordinary failed send is queued");
        for id in ids {
            outbox.clear(&id);
        }
    }

    #[test]
    fn send_outcome_lists_every_message_it_put_on_screen() {
        assert_eq!(SendOutcome::Single(MessageId(5)).message_ids(), vec![5]);
        assert_eq!(
            SendOutcome::Chunked { ids: vec![MessageId(7), MessageId(8)] }.message_ids(),
            vec![7, 8]
        );
        assert_eq!(
            SendOutcome::Document {
                stub_msg_id: MessageId(9),
                doc_msg_id: MessageId(10),
                doc_path: std::path::PathBuf::from("/tmp/x.html"),
            }
            .message_ids(),
            vec![9, 10]
        );
    }

    use super::*;

    #[test]
    fn no_marker_returns_the_body_unchanged() {
        // Every existing caller must keep its current behaviour: one segment,
        // byte-for-byte identical.
        let body = "一句話。\n\n第二段。";
        assert_eq!(split_on_marker(body), vec![body.to_string()]);
    }

    #[test]
    fn marker_on_its_own_line_breaks_the_message() {
        let body = "第一則的內容\n[KAGE_SPLIT]\n第二則的內容\n[KAGE_SPLIT]\n第三則";
        assert_eq!(
            split_on_marker(body),
            vec![
                "第一則的內容".to_string(),
                "第二則的內容".to_string(),
                "第三則".to_string(),
            ]
        );
    }

    // ---- One definition of "this line is a break" ----

    #[test]
    fn a_line_is_a_break_when_it_ends_with_the_marker() {
        assert_eq!(split_break_head("[KAGE_SPLIT]"), Some(""));
        assert_eq!(split_break_head("  [KAGE_SPLIT]  \r\n"), Some("  "));
        assert_eq!(
            split_break_head("我先去查一下，馬上回你。[KAGE_SPLIT]\n"),
            Some("我先去查一下，馬上回你。"),
            "黏在句尾：句子是內容，標記照樣執行"
        );
    }

    #[test]
    fn a_marker_that_does_not_end_its_line_is_not_a_break() {
        for line in [
            "你可以放 [KAGE_SPLIT] 這個標記來分段",
            "回來把正文第一行寫成 `[KAGE_SPLIT]`。",
            "變成「…馬上回你。[KAGE_SPLIT]」",
            "標記是 `[KAGE_SPLIT]`",
            "沒有標記的一行",
        ] {
            assert_eq!(split_break_head(line), None, "{line:?}");
        }
    }

    #[test]
    fn text_glued_in_front_of_a_marker_closes_with_its_own_segment() {
        let out = split_on_marker("我先去查一下，馬上回你。[KAGE_SPLIT]\n\n正文第一段\n[KAGE_SPLIT]\n正文第二段");
        assert_eq!(out, vec!["我先去查一下，馬上回你。", "正文第一段", "正文第二段"]);
        assert!(out.iter().all(|s| !s.contains("KAGE_SPLIT")));
    }

    #[test]
    fn marker_with_trailing_whitespace_still_splits() {
        // Models routinely leave a trailing space on a line.
        let out = split_on_marker("甲\n  [KAGE_SPLIT]  \n乙");
        assert_eq!(out, vec!["甲".to_string(), "乙".to_string()]);
    }

    #[test]
    fn marker_mentioned_inline_is_not_a_break() {
        // A reply explaining the feature must not shatter itself. Only a line
        // that is *exactly* the marker counts.
        let body = "你可以放 [KAGE_SPLIT] 這個標記來分段";
        assert_eq!(split_on_marker(body), vec![body.to_string()]);
    }

    #[test]
    fn empty_segments_are_dropped_not_sent_as_blanks() {
        // Marker first, doubled markers, marker last — none may become a
        // blank TG message.
        assert_eq!(
            split_on_marker("[KAGE_SPLIT]\n甲\n[KAGE_SPLIT]\n[KAGE_SPLIT]\n乙\n[KAGE_SPLIT]"),
            vec!["甲".to_string(), "乙".to_string()]
        );
    }

    #[test]
    fn trailing_marker_alone_still_gets_stripped() {
        // The common model slip: one marker at the very end. Yields a single
        // segment, so send_long's multi-segment path doesn't fire — the
        // stripped segment must still be what ships, or the literal
        // "[KAGE_SPLIT]" text reaches TG.
        let out = split_on_marker("整段回覆內容\n[KAGE_SPLIT]");
        assert_eq!(out, vec!["整段回覆內容".to_string()]);
        assert!(!out[0].contains(SPLIT_MARKER));
    }

    #[test]
    fn marker_only_body_yields_nothing_to_split() {
        // Caller must fall back to the raw body rather than send zero
        // messages, so this returns empty rather than a blank segment.
        assert!(split_on_marker("[KAGE_SPLIT]").is_empty());
        assert!(split_on_marker("[KAGE_SPLIT]\n[KAGE_SPLIT]").is_empty());
    }

    #[test]
    fn segments_preserve_internal_blank_lines() {
        // Paragraph structure inside one segment must survive — only the
        // marker lines are removed.
        let out = split_on_marker("標題\n\n內文第一段\n\n內文第二段\n[KAGE_SPLIT]\n下一則");
        assert_eq!(out[0], "標題\n\n內文第一段\n\n內文第二段");
        assert_eq!(out[1], "下一則");
    }

    #[test]
    fn split_short_text_returns_one_chunk() {
        let chunks = split_text("hello world", 1000, 950);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], "hello world");
    }

    #[test]
    fn split_at_paragraph_boundary() {
        let body = format!("{}\n\n{}", "a".repeat(600), "b".repeat(600));
        let chunks = split_text(&body, 1000, 1000);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].contains("aaa"));
        assert!(chunks[1].contains("bbb"));
    }

    #[test]
    fn split_at_line_boundary_when_paragraph_too_big() {
        let body = format!("{}\n{}\n{}", "a".repeat(400), "b".repeat(400), "c".repeat(400));
        let chunks = split_text(&body, 1000, 1000);
        // Each line is 400+1 chars; first two fit (802), third pushes
        // over → fresh chunk for third.
        assert!(chunks.len() >= 2);
        let rejoined: String = chunks.join("");
        assert_eq!(rejoined, body);
    }

    #[test]
    fn split_at_sentence_boundary_when_line_too_big() {
        let body = format!("{}。{}！{}", "a".repeat(400), "b".repeat(400), "c".repeat(400));
        let chunks = split_text(&body, 1000, 1000);
        assert!(chunks.len() >= 2);
        let rejoined: String = chunks.join("");
        assert_eq!(rejoined, body);
    }

    #[test]
    fn split_hard_chunks_giant_blob() {
        let body = "x".repeat(3000);
        let chunks = split_text(&body, 1000, 1000);
        assert!(chunks.len() >= 3);
        for c in &chunks {
            assert!(c.chars().count() <= 1000);
        }
        let rejoined: String = chunks.join("");
        assert_eq!(rejoined, body);
    }

    #[test]
    fn first_room_smaller_than_cont_room() {
        // Header eats 200 chars from first chunk's room.
        let body = format!("{}\n\n{}", "a".repeat(700), "b".repeat(700));
        let chunks = split_text(&body, 800, 1000); // first 800, cont 1000
        // First chunk room is 800, "a"*700 + "\n\n" = 702 chars — fits
        // alone; second paragraph "b"*700 fits in cont 1000.
        assert_eq!(chunks.len(), 2);
    }

    #[test]
    fn split_sentences_keeps_terminators_attached() {
        let pieces = split_sentences("Hello. World!Yes?\nMaybe.");
        assert_eq!(pieces, vec!["Hello.", " World!", "Yes?", "\nMaybe."]);
    }

    #[test]
    fn hard_chunk_respects_char_count_not_byte_count() {
        // 中 = 3 bytes in UTF-8 but 1 char. With max=3, each chunk
        // should have at most 3 chinese chars (not 3 bytes).
        let chunks = hard_chunk("中文測試文字", 3);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], "中文測");
        assert_eq!(chunks[1], "試文字");
    }

    #[test]
    fn split_text_lossless_roundtrip() {
        // Property: concat(split_text(body, ...)) == body, always.
        let body = "para 1 line A.\npara 1 line B.\n\npara 2 line A.\npara 2 line B 是中文。\n\n\
                    para 3 starts here.\nover and out.";
        let chunks = split_text(body, 100, 80);
        let rejoined: String = chunks.join("");
        assert_eq!(rejoined, body);
    }


    #[test]
    fn per_message_cap_stays_under_the_platform_hard_limit() {
        assert!(
            MAX_CHARS_PER_MSG < TELEGRAM_MAX_MESSAGE_CHARS,
            "MAX_CHARS_PER_MSG ({MAX_CHARS_PER_MSG}) 必須小於 Telegram 的硬上限 \
             ({TELEGRAM_MAX_MESSAGE_CHARS})。超過的訊息會被 TG 以 `message is too \
             long` 退回，而且不會重送——就這樣消失。"
        );
        // 續傳訊息會被加上 `(N/M)` 前綴，粗體/連結等 entity 也算進 TG 的字數，
        // 所以剛好卡在上限的 chunk 仍可能在線路上被拒。留一成餘裕。
        let headroom = TELEGRAM_MAX_MESSAGE_CHARS - MAX_CHARS_PER_MSG;
        assert!(
            headroom >= TELEGRAM_MAX_MESSAGE_CHARS / 10,
            "只剩 {headroom} 字的餘裕。`(N/M)` 前綴和 entity 計數都會吃掉空間，\
             至少要留 {} 字。",
            TELEGRAM_MAX_MESSAGE_CHARS / 10
        );
    }

    #[test]
    fn every_chunk_the_splitter_emits_fits_in_one_telegram_message() {
        // 比常數斷言更強：直接檢查真正產出的東西。就算有人繞過常數改了切分
        // 邏輯，只要切出超長的 chunk 這條就會紅。
        let long_line = "這是一段沒有任何換行也沒有標點可以斷的長文字".repeat(400);
        let paragraphs = (0..40)
            .map(|i| format!("第 {i} 段。{}", "內容內容內容。".repeat(30)))
            .collect::<Vec<_>>()
            .join("\n\n");

        for body in [long_line.as_str(), paragraphs.as_str()] {
            for chunk in split_text(body, MAX_CHARS_PER_MSG, MAX_CHARS_PER_MSG) {
                assert!(
                    chunk.chars().count() <= TELEGRAM_MAX_MESSAGE_CHARS,
                    "切出了 {} 字的 chunk，超過 TG 上限 {}——這則會被退回並消失",
                    chunk.chars().count(),
                    TELEGRAM_MAX_MESSAGE_CHARS
                );
            }
        }
    }

    #[test]
    fn chunked_ceiling_is_a_whole_number_of_messages() {
        // MAX_CHUNKED_CHARS 是「超過這個長度就改用 HTML 附件」的門檻，設計上
        // 等於整數則訊息（目前 3 則）。不是整數倍的話，最後一則會是零碎長度，
        // 而「幾則以內算合理」這個判斷就失去依據。
        assert_eq!(
            MAX_CHUNKED_CHARS % MAX_CHARS_PER_MSG,
            0,
            "MAX_CHUNKED_CHARS ({MAX_CHUNKED_CHARS}) 應該是 MAX_CHARS_PER_MSG \
             ({MAX_CHARS_PER_MSG}) 的整數倍"
        );
        let msgs = MAX_CHUNKED_CHARS / MAX_CHARS_PER_MSG;
        assert!(
            (2..=4).contains(&msgs),
            "分段上限等於 {msgs} 則訊息。超過 4 則就該走 HTML 附件了——\
             長文改以附件送出。"
        );
    }

    #[test]
    fn bursts_stay_small_and_actually_pause() {
        assert!(BURST_LIMIT >= 1, "至少要能送一則");
        assert!(
            BURST_LIMIT <= 3,
            "連發 {BURST_LIMIT} 則太多。目的就是不要一次淹掉手機通知列。"
        );
        assert!(
            BURST_PAUSE >= Duration::from_secs(1),
            "暫停 {:?} 太短，起不到讓客戶端渲染的作用",
            BURST_PAUSE
        );
    }

    #[test]
    fn entity_rejection_falls_back_to_plain_text_before_parking() {
        let src = include_str!("tg_sender.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let arm_at = body
            .find("can't parse entities")
            .expect("the retry loop must recognise TG's entity-rejection error");
        let arm: String = body[arm_at..].chars().take(1200).collect();
        let plain_at = arm.find("send_plain(").expect("must resend via the plain-text door");
        let park_at = arm.find("Self::park(").expect("parking must still happen for real failures");
        assert!(
            plain_at < park_at,
            "the plain resend must be attempted BEFORE the message is parked as failed:\n{arm}"
        );
    }
}
