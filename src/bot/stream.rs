
use super::stray_tokens::{StrayTokens, code_fence_state};
use std::borrow::Cow;
use std::time::Duration;
// tokio's clock, the same as the system's outside tests; a test on a paused
// runtime can then drive the throttle and the 429 waits without waiting.
use tokio::time::Instant;

pub(crate) fn strip_split_markers(raw: &str) -> Cow<'_, str> {
    if !raw.contains("[KAGE_") {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    // `split_inclusive` keeps each line's newline attached, so removing a line
    // leaves the rest of the text byte-identical (including whether the input
    // ended with a newline).
    for line in raw.split_inclusive('\n') {
        if is_kage_marker_line(line) {
            continue;
        }
        // Text glued in front of a split marker: the text is content, the
        // marker is not. Same rule the boundary search below uses, so what is
        // shown mid-stream and where the message is finally cut cannot differ.
        if let Some(head) = crate::bot::tg_sender::split_break_head(line) {
            out.push_str(head);
            out.push_str(&line[line.trim_end_matches(['\r', '\n']).len()..]);
            continue;
        }
        out.push_str(line);
    }
    Cow::Owned(out)
}

/// Render a segment without control markers or stray words. Prefixes are
/// supplied by kage and do not participate in the model-text rule.
fn display_text<'a>(
    raw: &'a str,
    prefix: &str,
    tokens: Option<&StrayTokens>,
    in_code: bool,
) -> Cow<'a, str> {
    let shown = strip_split_markers(raw);
    let Some(tokens) = tokens else { return shown };
    let body = shown.strip_prefix(prefix).unwrap_or(&shown);
    match tokens.strip_from(body, in_code).0 {
        Cow::Borrowed(_) => shown,
        Cow::Owned(mut filtered) => {
            filtered.insert_str(0, &shown[..shown.len() - body.len()]);
            Cow::Owned(filtered)
        }
    }
}

/// A reply that ended mid-line, without a last line that is one of kage's
/// control markers still being written.
///
/// A finished marker line never reaches the screen ([`strip_split_markers`]),
/// and while a reply is arriving an unfinished one is gone again with the
/// update that follows. A reply cut short has no update to follow: a marker
/// stopped before its `]` would stay up as text, with whatever it was telling
/// kage. The prefix is kage's own and is never taken for a marker.
fn without_unfinished_marker<'a>(raw: &'a str, prefix: &str) -> &'a str {
    const OPENING: &str = "[KAGE_";
    let body_at = if raw.starts_with(prefix) { prefix.len() } else { 0 };
    let last = raw[body_at..].rfind('\n').map_or(body_at, |i| body_at + i + 1);
    let line = raw[last..].trim();
    let being_written =
        !line.is_empty() && !line.ends_with(']') && (line.starts_with(OPENING) || OPENING.starts_with(line));
    if being_written { &raw[..last] } else { raw }
}

/// Byte offsets of the first complete break line in `buf` — a terminated line
/// that ends with `[KAGE_SPLIT]` ([`crate::bot::tg_sender::split_break_head`]).
///
/// Returns `(cut, resume)` — text before `cut` belongs to the segment being
/// closed, text from `resume` starts the next one.
///
/// **Only a terminated line counts.** A marker still arriving one character at
/// a time (`[KAGE_` …) is indistinguishable from a sentence that happens to
/// start the same way until its newline lands, and splitting on a guess would
/// cut a message in half mid-word. Waiting costs one throttle interval;
/// guessing wrong is visible forever.
pub(crate) fn find_split_boundary(buf: &str) -> Option<(usize, usize)> {
    let marker = marker_boundary(buf);
    let body = &buf[..marker.map_or(buf.len(), |m| m.0)];
    if let Some(cut) = size_boundary(body) {
        return Some((cut, cut));
    }
    marker
}

// Reserve space for the model tag and terminal, even for astral emoji.
// Do not split a hidden control line in two, exposing the second half.
pub(crate) fn size_boundary(body: &str) -> Option<usize> {
    let mut units = 0;
    for (i, c) in body.char_indices() {
        units += c.len_utf16();
        if units > 3500 {
            let prefix = &body[..i];
            let line = prefix.rfind('\n').map_or(0, |p|p+1);
            if let Some(pos) = body[line..].find("[KAGE_").filter(|p|line+*p<i) {
                let start = line + pos;
                if !prefix[start..].contains(']') {
                    return (start > 0).then_some(start);
                }
            }
            if i - line < 256 {
                return Some(line);
            }
            // The first character beyond the limit may be the second '{'.
            // Keep even a still-arriving mention on one message so outbound
            // can expand it without relying on a later full-answer rewrite.
            if let Some((before, _)) = body[..i + c.len_utf8()].rsplit_once("{{")
                && !before.is_empty()
            {
                let partial = &prefix[before.len()..];
                if "{{mention:".starts_with(partial)
                    || (partial.starts_with("{{mention:") && !partial.contains("}}"))
                {
                    return Some(before.len());
                }
            }
            return Some(i);
        }
    }
    None
}

fn marker_boundary(buf: &str) -> Option<(usize, usize)> {
    if !buf.contains(crate::bot::tg_sender::SPLIT_MARKER) {
        return None;
    }
    let mut offset = 0usize;
    for line in buf.split_inclusive('\n') {
        // No trailing newline → the line is still being received.
        if !line.ends_with('\n') {
            break;
        }
        // `head` is a prefix of `line`, so its length is where the marker
        // starts: anything glued in front of it stays with the closing message.
        if let Some(head) = crate::bot::tg_sender::split_break_head(line) {
            return Some((offset + head.len(), offset + line.len()));
        }
        offset += line.len();
    }
    None
}

fn is_kage_marker_line(line: &str) -> bool {
    let t = line.trim_end_matches(['\r', '\n']).trim();
    t == crate::bot::tg_sender::SPLIT_MARKER
        || crate::proactive::hides_marker_line(t)
        || (t.starts_with("[KAGE_") && t.ends_with(']'))
}

pub(crate) fn stream_text_is_stale(streamed_body: Option<&str>, final_body: &str) -> bool {
    match streamed_body {
        Some(streamed) => streamed != final_body,
        None => false,
    }
}


pub(crate) fn pair_chunks_with_segments<'a>(
    segment_ids: &[i32],
    chunks: &'a [String],
) -> Vec<(usize, i32, &'a String)> {
    let lead = segment_ids.len().saturating_sub(chunks.len());
    segment_ids
        .iter()
        .enumerate()
        .skip(lead)
        .zip(chunks.iter())
        .map(|((index, mid), chunk)| (index, *mid, chunk))
        .collect()
}

/// What may still be rewritten on screen once a streamed reply is final.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StreamRewrite<'a> {
    /// Leave every message as it is.
    Nothing,
    /// Rewrite each of these messages with its own chunk:
    /// `(segment position, message id, chunk)`.
    Segments(Vec<(usize, i32, &'a String)>),
    /// Rewrite the one streamed message with the whole reply.
    Whole,
}

/// What the adapter still does to the screen once a streamed reply is final.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AfterStream<'a> {
    pub rewrite: StreamRewrite<'a>,
    /// Whether `chunks[1..]` still go out as messages of their own.
    pub send_continuations: bool,
}

/// Decide [`AfterStream`] from what the pump reported.
///
/// With missing or unaligned receipts nothing is rewritten or resent: the
/// segments no longer line up with the chunks by position, so a rewrite could
/// write one segment's text over another's, and a resend repeats the calls
/// Telegram just kept refusing. Otherwise a live-split reply (`segment_ids`
/// non-empty) can only rewrite an exact suffix of the posted segments. The pump
/// already posted every segment — and a single streamed message is rewritten
/// whole when `whole_needs_rewrite`.
pub(crate) fn plan_after_stream<'a>(
    segment_ids: &[i32],
    unsent: &[usize],
    posted: &[String],
    chunks: &'a [String],
    whole_needs_rewrite: bool,
    continuations_wanted: bool,
) -> AfterStream<'a> {
    if !unsent.is_empty() || posted.len() != segment_ids.len() {
        return AfterStream { rewrite: StreamRewrite::Nothing, send_continuations: false };
    }
    if !segment_ids.is_empty() {
        // The pump splits before removing control lines. Cleanup or automatic
        // headings can move the cuts even when both lists have the same length.
        // Outbound already renders mentions on send. Keep those messages intact
        // unless every proposed edit has the exact body posted to that id.
        if !posted.ends_with(chunks) {
            return AfterStream { rewrite: StreamRewrite::Nothing, send_continuations: false };
        }
        return AfterStream {
            rewrite: StreamRewrite::Segments(pair_chunks_with_segments(segment_ids, chunks)),
            send_continuations: false,
        };
    }
    AfterStream {
        rewrite: if whole_needs_rewrite { StreamRewrite::Whole } else { StreamRewrite::Nothing },
        send_continuations: continuations_wanted,
    }
}

/// Drop kage's own control lines and trim, so the comparison sees only what a
/// reader would have seen.
fn normalise_for_coverage(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("[KAGE_"))
        .collect::<Vec<_>>()
        .join("\n")
}

use async_trait::async_trait;
use tokio::sync::mpsc::Receiver;

use crate::bot::dispatcher::DispatchError;

pub const MIN_INTERVAL: Duration = Duration::from_millis(2500);
pub const MIN_CHAR_DELTA: usize = 50;
/// How many tries the last text a message gets (closing a segment, the final
/// flush, the reply-tag correction) is given before the pump gives up, the
/// first included. Finishing a message spends its last try on posting the
/// text as a new message instead of editing. A segment that is still not on
/// screen when the reply ends gets this many more tries as a new message.
///
/// Every 429 in between is waited out in full, however long Telegram asks
/// for: a try sent sooner is refused again. The number of tries is the bound,
/// not the length of a wait.
///
/// These are the tries that wait. Before the stream ends, a segment's close
/// is one try that never waits, made whenever the chat takes calls; those are
/// not counted here.
pub const MAX_EDIT_ATTEMPTS: usize = 4;

/// What the pump returns to its caller — the final accumulated text plus
/// the message_id of the persistent reply message. The message_id is
/// useful for downstream emoji reactions (👍 / 👎) and for the reviewer
/// to edit / delete the message in place when it blocks a leak.
#[derive(Debug, Clone, Default)]
pub struct StreamedReply {
    /// Full reply text the model produced (deltas concatenated).
    pub text: String,
    /// Raw user-facing progress from a separate commentary stream, when posted.
    pub commentary_text: Option<String>,
    /// `message_id` of the persistent reply message. `None` only when the
    /// stream produced zero non-empty chunks (no message was ever sent —
    /// caller should treat as `Backend` error).
    pub final_message_id: Option<i32>,
    pub segments: Vec<String>,
    /// Telegram message ids aligned one-to-one with [`Self::segments`].
    ///
    /// Post-processing (notably `{{mention:role}}` → HTML links) must edit the
    /// segment that contains the placeholder. Keeping only the final id made a
    /// mention in the first segment overwrite the last segment with its text.
    pub segment_message_ids: Vec<i32>,
    /// Segments no message shows in full, by position among every segment
    /// the reply had (`0` is the first). Telegram refused every try, the
    /// resend at the end of the reply included.
    ///
    /// [`Self::segments`] and [`Self::segment_message_ids`] leave these out,
    /// so they no longer line up with the final chunks by position: with any
    /// listed here, nothing may be rewritten by pairing the two (see
    /// [`pair_chunks_with_segments`]).
    pub unsent_segments: Vec<usize>,
    /// Messages left on screen showing only an earlier, shorter draft of a
    /// segment — the last edit never landed and the complete text went up as
    /// a new message (or not at all). They are on screen but not in
    /// [`Self::segment_message_ids`], so anything that looks a message up by
    /// id (`/trace`) has to be given them separately.
    pub partial_message_ids: Vec<i32>,
    /// The answer channel closed with nothing in it, so this reply carries
    /// only the drafts an earlier stream left on screen. The caller still has
    /// to check that the completion has an answer.
    pub answer_never_streamed: bool,
}

/// Abstraction over the two TG HTTP calls the pump needs. The production
/// impl ([`HttpTgSender`]) talks to api.telegram.org; the test impl in
/// the `tests` submodule records every call so we can assert pump
/// behaviour without spinning up a real bot.
#[async_trait]
pub trait TgSender: Send + Sync {
    /// `sendMessage` — anchor a new message in the target chat/thread.
    ///
    /// Reports what Telegram did with it, so a 429 can be waited out and the
    /// message sent again rather than given up on.
    async fn send_message(&self, text: &str) -> SendOutcome;

    /// `editMessageText` — update an existing message's text.
    ///
    /// Reports what Telegram did with it. An edit that was not delivered
    /// leaves the message showing its previous text, so the pump must not
    /// count it as sent.
    async fn edit_message(&self, message_id: i32, text: &str) -> EditOutcome;
}

/// What Telegram did with one `editMessageText`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditOutcome {
    /// The message now shows the text — including Telegram's "message is
    /// not modified", which means it already did.
    Delivered,
    /// 429 Too Many Requests. Nothing changed on screen; the same edit may
    /// be sent again once this much time has passed.
    RetryAfter(Duration),
    /// Any other failure. Sending the same edit again would fail the same way.
    Failed,
}

/// What Telegram did with one `sendMessage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// Posted as the message with this id.
    Sent(i32),
    /// 429 Too Many Requests. Nothing was posted; the same message may be
    /// sent again once this much time has passed.
    RetryAfter(Duration),
    /// Any other failure.
    Failed,
}

/// When this chat takes calls again after a 429.
///
/// Telegram throttles the whole chat, not one method: a message sent while
/// an edit is cooling down is refused as well. So one deadline covers every
/// call the pump makes. It is kept rather than slept on: in the middle of a
/// reply the pump keeps reading the model's output while it waits, and only
/// the last text a message gets waits for it.
#[derive(Debug, Default)]
struct Cooldown(Option<Instant>);

impl Cooldown {
    /// Telegram asked for `wait`. A later deadline already set stays.
    fn start(&mut self, wait: Duration) {
        let until = Instant::now() + wait;
        self.0 = Some(self.0.map_or(until, |set| set.max(until)));
    }

    /// Whether a call now would be refused.
    fn active(&self) -> bool {
        self.0.is_some_and(|until| Instant::now() < until)
    }

    /// Sleep until the chat takes calls again; at once when it already does.
    async fn wait(&mut self) {
        if let Some(until) = self.0.take() {
            tokio::time::sleep_until(until).await;
        }
    }
}

/// How closing a message went in the middle of a reply, where the pump may
/// not wait (see [`StreamPump::close_without_waiting`]).
enum MidClose {
    /// This message shows the segment in full.
    Shown(i32),
    /// Telegram asked for a wait. The segment is closed once it is over.
    Later,
    /// Refused for a reason a wait would not change. The segment is posted
    /// again before the reply ends.
    Refused,
}

/// One `[KAGE_SPLIT]`-delimited segment of a reply, in the order the model
/// wrote them.
struct Slot {
    /// What [`StreamedReply::segments`] reports for it.
    body: String,
    /// The text its message shows, the stream prefix included.
    shown: String,
    /// The message showing all of it, if any.
    id: Option<i32>,
    /// How many characters of it the reader still lacks when the slot was
    /// closed (screen self-check).
    missing: usize,
}

/// The pump itself — wraps any [`TgSender`] and feeds it a delta stream
/// throttled to safe TG rates.
pub struct StreamPump<'a> {
    sender: &'a dyn TgSender,
    /// Carried from one call to the next — the reply tag, each stream of the
    /// turn, the tag correction — because Telegram's wait covers the chat,
    /// not the call that was refused.
    cooldown: std::sync::Mutex<Cooldown>,
}

impl<'a> StreamPump<'a> {
    /// Construct a pump that emits through `sender`.
    pub fn new(sender: &'a dyn TgSender) -> Self {
        Self { sender, cooldown: std::sync::Mutex::new(Cooldown::default()) }
    }

    /// The chat's cooldown, for a call that awaits; [`Self::put_cooldown`]
    /// hands it back. Taken rather than borrowed: a lock cannot be held across
    /// an await.
    fn take_cooldown(&self) -> Cooldown {
        std::mem::take(&mut *self.cooldown.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn put_cooldown(&self, cooldown: Cooldown) {
        *self.cooldown.lock().unwrap_or_else(|e| e.into_inner()) = cooldown;
    }

    pub async fn send_standalone(&self, text: &str) -> Option<i32> {
        let mut cooldown = self.take_cooldown();
        let sent = self.post_until_delivered(text, MAX_EDIT_ATTEMPTS, &mut cooldown).await;
        self.put_cooldown(cooldown);
        if sent.is_none() {
            tracing::error!(
                target: "kage::bot::stream",
                "standalone message never landed — Telegram refused every try"
            );
        }
        sent
    }

    /// Send a standalone message now or not at all: one try, and none while
    /// the chat cools down. For the reply tag, which goes out before the agent
    /// starts — waiting there would hold the agent up. A 429 is remembered, so
    /// the reply that follows waits it out instead of walking into it.
    pub async fn try_send_standalone(&self, text: &str) -> Option<i32> {
        let mut cooldown = self.take_cooldown();
        let sent = if cooldown.active() {
            tracing::info!(
                target: "kage::bot::stream",
                "standalone message not sent — the chat is cooling down"
            );
            None
        } else {
            match self.sender.send_message(text).await {
                SendOutcome::Sent(message_id) => Some(message_id),
                SendOutcome::RetryAfter(wait) => {
                    cooldown.start(wait);
                    None
                }
                SendOutcome::Failed => None,
            }
        };
        self.put_cooldown(cooldown);
        sent
    }

    pub async fn edit_standalone(&self, message_id: i32, text: &str) {
        let mut cooldown = self.take_cooldown();
        let outcome = self
            .edit_until_delivered(message_id, text, MAX_EDIT_ATTEMPTS, &mut cooldown)
            .await;
        self.put_cooldown(cooldown);
        if outcome != EditOutcome::Delivered {
            tracing::error!(
                target: "kage::bot::stream",
                message_id,
                ?outcome,
                "standalone edit never landed — the message keeps its previous text"
            );
        }
    }

    /// Send an edit until Telegram takes it or `attempts` run out, waiting
    /// out every 429 in full first. Returns `Delivered`, or what the last try
    /// got back; a 429 on the last try is left in `cooldown` for whatever is
    /// sent next.
    ///
    /// For edits that carry the last text a message will ever get. Dropping
    /// one of those after a 429 left the message cut short for good: nothing
    /// later would edit it again.
    async fn edit_until_delivered(
        &self,
        message_id: i32,
        text: &str,
        attempts: usize,
        cooldown: &mut Cooldown,
    ) -> EditOutcome {
        let mut outcome = EditOutcome::Failed;
        for _ in 0..attempts {
            cooldown.wait().await;
            outcome = self.sender.edit_message(message_id, text).await;
            match outcome {
                EditOutcome::RetryAfter(wait) => cooldown.start(wait),
                EditOutcome::Delivered | EditOutcome::Failed => break,
            }
        }
        outcome
    }

    /// Post `text` as a new message until Telegram takes it or `attempts` run
    /// out, waiting out every 429 in full first. `None` when it never landed.
    async fn post_until_delivered(
        &self,
        text: &str,
        attempts: usize,
        cooldown: &mut Cooldown,
    ) -> Option<i32> {
        for _ in 0..attempts {
            cooldown.wait().await;
            match self.sender.send_message(text).await {
                SendOutcome::Sent(message_id) => return Some(message_id),
                SendOutcome::RetryAfter(wait) => cooldown.start(wait),
                SendOutcome::Failed => return None,
            }
        }
        None
    }

    /// Give a message the last text it will ever get — at a `[KAGE_SPLIT]`
    /// or at the end of the reply.
    ///
    /// Edits it in place while Telegram lets it. When the edit never lands,
    /// the complete text goes up as a new message underneath; the
    /// half-finished one stays, because the screen only ever grows. Returns
    /// the id of the message that now shows `text`, or `None` when neither
    /// landed, so the caller does not count the segment as on screen.
    ///
    /// The edits and the new message share [`MAX_EDIT_ATTEMPTS`] tries: the
    /// last is always kept for the new message, and an edit refused for any
    /// reason but a 429 hands every try it did not use to the new message.
    async fn finish_message(
        &self,
        message_id: i32,
        text: &str,
        cooldown: &mut Cooldown,
    ) -> Option<i32> {
        let mut tried = 0;
        while tried < MAX_EDIT_ATTEMPTS - 1 {
            tried += 1;
            match self.edit_until_delivered(message_id, text, 1, cooldown).await {
                EditOutcome::Delivered => return Some(message_id),
                // Kept in `cooldown`: whatever goes next waits it out first.
                EditOutcome::RetryAfter(_) => {}
                // Editing again would fail the same way; a new message may not.
                EditOutcome::Failed => break,
            }
        }
        let fresh = self
            .post_until_delivered(text, MAX_EDIT_ATTEMPTS - tried, cooldown)
            .await;
        match fresh {
            Some(new_message_id) => tracing::warn!(
                target: "kage::bot::stream",
                message_id,
                new_message_id,
                "last edit never landed — posted the complete text as a new message"
            ),
            None => tracing::error!(
                target: "kage::bot::stream",
                message_id,
                "last edit and the new message both failed — the message shows an earlier, shorter draft"
            ),
        }
        fresh
    }

    /// Close a message at a `[KAGE_SPLIT]` in the middle of a reply. Nothing
    /// here waits — the pump has to keep reading the model's output, and a
    /// wait Telegram asks for can run to minutes — so it is one try, made
    /// while the chat takes calls: an edit of the message when it has one,
    /// and a new message when it has none or the edit was refused for good.
    ///
    /// [`MidClose::Later`] leaves the segment for the next chunk after the
    /// wait, or for the end of the stream, where closing it does wait
    /// ([`Self::finish_message`]). An edit refused for good drops
    /// `message_id`, so the next try goes straight to a new message.
    async fn close_without_waiting(
        &self,
        message_id: &mut Option<i32>,
        text: &str,
        cooldown: &mut Cooldown,
    ) -> MidClose {
        if let Some(mid) = *message_id {
            match self.sender.edit_message(mid, text).await {
                EditOutcome::Delivered => return MidClose::Shown(mid),
                EditOutcome::RetryAfter(wait) => {
                    cooldown.start(wait);
                    return MidClose::Later;
                }
                // Editing again would fail the same way; a new message may
                // not. The half-finished one stays, the screen only grows.
                EditOutcome::Failed => {
                    tracing::warn!(
                        target: "kage::bot::stream",
                        message_id = mid,
                        "last edit refused — the complete text goes up as a new message"
                    );
                    *message_id = None;
                }
            }
        }
        match self.sender.send_message(text).await {
            SendOutcome::Sent(new_message_id) => MidClose::Shown(new_message_id),
            SendOutcome::RetryAfter(wait) => {
                cooldown.start(wait);
                MidClose::Later
            }
            SendOutcome::Failed => MidClose::Refused,
        }
    }

    /// Drain `stream` into the sender. Returns when the channel closes
    /// (dispatcher finished). Throttles edits so we don't spam TG.
    ///
    /// `prefix` is prepended to every TG update — used by the pipeline to
    /// stamp the `[agent#model/effort/level]` tag at the front so the
    /// user can see which agent is responding from the first chunk
    /// onward. Pass `""` for a bare-text stream.
    pub async fn pump(
        &self,
        stream: Receiver<Result<String, DispatchError>>,
        prefix: &str,
    ) -> Result<StreamedReply, DispatchError> {
        self.pump_filtered(relay(stream), prefix, None).await
    }

    async fn pump_filtered(
        &self,
        mut stream: Receiver<Result<String, DispatchError>>,
        prefix: &str,
        tokens: Option<&StrayTokens>,
    ) -> Result<StreamedReply, DispatchError> {
        let mut accumulated = prefix.to_string();
        let mut in_code = false;
        let initial_len = accumulated.len();
        let mut last_sent_len: usize = initial_len;
        let mut last_update = Instant::now();
        let mut message_id: Option<i32> = None;
        // Unlike `message_id`, this survives a trailing split marker. The
        // latter intentionally resets the current segment to "not anchored";
        // forgetting the last successful anchor makes the adapter believe
        // nothing streamed and send the whole reply again.
        let mut last_message_id: Option<i32> = None;
        // Everything the model has produced, markers included — the caller's
        // `text` contract has not changed.
        let mut full = String::new();
        // Every segment closed so far, in order, and the message showing it.
        let mut slots: Vec<Slot> = Vec::new();
        // Messages left showing a shorter draft of a segment that went up
        // again as a new message, or not at all.
        let mut partial_ids: Vec<i32> = Vec::new();
        let mut cooldown = self.take_cooldown();

        loop {
            let next = stream.recv().await;
            let finished = next.is_none();
            if let Some(chunk_result) = next {
                let chunk = match chunk_result {
                    Ok(chunk) => chunk,
                    Err(e) => {
                        // The turn was cut short: stopped, out of time, or
                        // the backend failed. What the model had written up
                        // to here stays the reader's, so the part the
                        // throttle was still holding goes up before the
                        // error is handed on. One try, and none while the
                        // chat cools down: the caller's own notice of the
                        // failure comes next and must not wait behind this.
                        //
                        // A control marker stopped before its `]` is left
                        // out, and taken down where an update had already
                        // put its start up: nothing later would remove it.
                        let segment_prefix = if slots.is_empty() { prefix } else { "" };
                        let written = without_unfinished_marker(&accumulated, segment_prefix);
                        // The start of a marker on screen is the one thing
                        // here worth waiting out a cooldown for: it must not
                        // be what the chat is left showing.
                        let marker_on_screen = message_id.is_some() && written.len() < last_sent_len;
                        if marker_on_screen {
                            cooldown.wait().await;
                        }
                        let out_of_step = message_id.is_none() || written.len() != last_sent_len;
                        if out_of_step && !cooldown.active() {
                            let shown = display_text(written, segment_prefix, tokens, in_code);
                            let body = shown.strip_prefix(segment_prefix).unwrap_or(&shown);
                            let nothing_to_show = body.trim().is_empty();
                            match message_id {
                                // No message yet, and no text to start one with.
                                None if nothing_to_show => {}
                                None => {
                                    if let SendOutcome::RetryAfter(wait) = self.sender.send_message(&shown).await {
                                        cooldown.start(wait);
                                    }
                                }
                                // With nothing to show, the message was
                                // showing the start of a marker and no more.
                                // An edit cannot leave it empty, so an
                                // ellipsis stands in for the reply that got
                                // no further.
                                Some(mid) => {
                                    let stand_in = format!("{segment_prefix}…");
                                    let left: &str = if nothing_to_show { &stand_in } else { &shown };
                                    // The edit that takes a marker down is
                                    // sent again after a 429, as often as the
                                    // last text of a message is: nothing
                                    // later would remove the marker. Held
                                    // words get the one try, and a 429 on it
                                    // is left for whatever is sent next.
                                    let tries = if marker_on_screen { MAX_EDIT_ATTEMPTS } else { 1 };
                                    let outcome = self.edit_until_delivered(mid, left, tries, &mut cooldown).await;
                                    if marker_on_screen && outcome != EditOutcome::Delivered {
                                        tracing::error!(
                                            target: "kage::bot::stream",
                                            message_id = mid,
                                            ?outcome,
                                            "reply cut short — the start of a control marker stays on screen"
                                        );
                                    }
                                }
                            }
                        }
                        self.put_cooldown(cooldown);
                        return Err(e);
                    }
                };
                if chunk.is_empty() {
                    continue;
                }
                accumulated.push_str(&chunk);
                full.push_str(&chunk);
            }

            while finished || !cooldown.active() {
                let Some((cut, resume)) = find_split_boundary(&accumulated) else {
                    break;
                };
                let first_segment = slots.is_empty();
                let segment_prefix = if first_segment { prefix } else { "" };
                let head = display_text(&accumulated[..cut], segment_prefix, tokens, in_code)
                    .trim_end().to_string();
                let tail = accumulated[resume..].to_string();
                let head_body = if first_segment {
                    head.strip_prefix(prefix).unwrap_or(&head)
                } else {
                    &head
                }
                .trim_end()
                .to_string();
                if head_body.is_empty() {
                    // A marker with nothing before it (leading marker, or two
                    // in a row) is a no-op — an empty message helps no one.
                    //
                    // `last_sent_len` must shrink with the buffer: it indexes
                    // into `accumulated`, and skipping this branch without
                    // updating it underflowed the `char_delta` subtraction
                    // below on a reply with two markers in a row.
                    // A leading marker consumed the prefix along with the
                    // empty head. Keep it for the first real segment.
                    accumulated = if first_segment {
                        format!("{prefix}{tail}")
                    } else {
                        tail
                    };
                    last_sent_len = accumulated.len();
                    continue;
                }
                // The last text this message gets: rather than leave it
                // ending mid-sentence, wait out a 429 or post it anew — at
                // the end of the stream. Before that, one try that never
                // waits.
                let anchored = message_id;
                let closed_id = if finished {
                    match message_id {
                        None => self.post_until_delivered(&head, MAX_EDIT_ATTEMPTS, &mut cooldown).await,
                        Some(mid) => self.finish_message(mid, &head, &mut cooldown).await,
                    }
                } else {
                    let closed = self.close_without_waiting(&mut message_id, &head, &mut cooldown).await;
                    // An edit refused for good drops the anchor: that message
                    // stays up with the shorter draft, whatever happens next.
                    if let Some(old) = anchored {
                        if message_id != anchored && !partial_ids.contains(&old) {
                            partial_ids.push(old);
                        }
                    }
                    match closed {
                        MidClose::Shown(mid) => Some(mid),
                        MidClose::Refused => None,
                        // The marker stays in `accumulated` until then.
                        MidClose::Later => break,
                    }
                };
                if finished {
                    if let Some(old) = anchored {
                        if closed_id != Some(old) && !partial_ids.contains(&old) {
                            partial_ids.push(old);
                        }
                    }
                }
                if let Some(mid) = closed_id {
                    last_message_id = Some(mid);
                }
                // A segment no message shows in full is posted again before
                // the reply ends, below.
                let missing = match message_id {
                    Some(_) => accumulated.get(last_sent_len.min(cut)..cut).map_or(0, |t| strip_split_markers(t).trim_end().chars().count()),
                    None => head.chars().count(),
                };
                if tokens.is_some() {
                    in_code = code_fence_state(&head_body, in_code);
                }
                slots.push(Slot { body: head_body, shown: head, id: closed_id, missing });
                // Next segment starts fresh: no anchor, nothing sent yet.
                message_id = None;
                accumulated = tail;
                last_sent_len = accumulated.len();
                last_update = Instant::now();
            }
            if finished {
                break;
            }
            if accumulated.is_empty() {
                continue;
            }
            // A segment still waiting to be closed: an update now would show
            // it and the start of the next one in the same message.
            if find_split_boundary(&accumulated).is_some() {
                continue;
            }

            let now = Instant::now();
            let elapsed = now.duration_since(last_update);
            // Saturating because a panic here costs the whole reply. The
            // branches above keep the two in step; this is the seatbelt.
            let char_delta = accumulated.len().saturating_sub(last_sent_len);

            let should_emit = if message_id.is_none() {
                char_delta >= MIN_CHAR_DELTA
            } else {
                elapsed >= MIN_INTERVAL && char_delta >= MIN_CHAR_DELTA
            };
            // While the chat cools down after a 429 every call is refused, so
            // none is made. The pump keeps reading the model's output rather
            // than sleeping: a long wait here would back the stream up into
            // the model's process. Whatever piles up goes out with the next
            // update after the wait, or with the final flush.
            if !should_emit || cooldown.active() {
                continue;
            }

            let segment_prefix = if slots.is_empty() { prefix } else { "" };
            let shown = display_text(&accumulated, segment_prefix, tokens, in_code);
            match message_id {
                None => {
                    match self.sender.send_message(&shown).await {
                        SendOutcome::Sent(mid) => {
                            message_id = Some(mid);
                            last_message_id = Some(mid);
                        }
                        SendOutcome::RetryAfter(wait) => cooldown.start(wait),
                        SendOutcome::Failed => {}
                    }
                    last_sent_len = accumulated.len();
                }
                // Only a delivered edit counts as shown. One that did not
                // land leaves `last_sent_len` behind, so the next edit — or
                // the final flush — still sends what it carried.
                Some(mid) => match self.sender.edit_message(mid, &shown).await {
                    EditOutcome::Delivered => last_sent_len = accumulated.len(),
                    EditOutcome::RetryAfter(wait) => cooldown.start(wait),
                    EditOutcome::Failed => {}
                },
            }
            last_update = now;
        }

        // Stream closed — zero-chunk guard.
        if full.is_empty() {
            self.put_cooldown(cooldown);
            return Err(DispatchError::NoOutput {
                agent: "<streaming>".to_string(),
                vendor: None,
            });
        }

        // Final flush — make sure the last bit of text actually landed.
        let first_segment = slots.is_empty();
        let segment_prefix = if first_segment { prefix } else { "" };
        let shown = display_text(&accumulated, segment_prefix, tokens, in_code).into_owned();
        let last = if first_segment {
            shown.strip_prefix(prefix).unwrap_or(&shown)
        } else {
            &shown
        }
        .trim_end()
        .to_string();
        // For the screen self-check: how much of the last version the reader
        // was still missing when the final flush began.
        let tail_target = message_id;
        let tail_missing = match message_id {
            Some(_) => accumulated.get(last_sent_len..).map_or(0, |t| t.chars().count()),
            None => shown.chars().count(),
        };
        if !last.is_empty() {
            let id = match message_id {
                None => self.post_until_delivered(&shown, MAX_EDIT_ATTEMPTS, &mut cooldown).await,
                Some(mid) if accumulated.len() == last_sent_len => Some(mid),
                // `None` when nothing shows all of it.
                Some(mid) => self.finish_message(mid, &shown, &mut cooldown).await,
            };
            if id.is_some() {
                last_message_id = id;
            }
            if let Some(old) = message_id {
                if id != Some(old) && !partial_ids.contains(&old) {
                    partial_ids.push(old);
                }
            }
            slots.push(Slot { body: last, shown, id, missing: tail_missing });
        }

        // Before the reply ends, every segment no message shows in full goes
        // up again as a new message. It lands below what
        // is already there — the screen only grows — but keeps its own place
        // in `segments`, so whatever pairs segments with chunks afterwards
        // still finds each chunk's message.
        for (position, slot) in slots.iter_mut().enumerate() {
            if slot.id.is_some() {
                continue;
            }
            slot.id = self.post_until_delivered(&slot.shown, MAX_EDIT_ATTEMPTS, &mut cooldown).await;
            match slot.id {
                Some(new_message_id) => tracing::warn!(
                    target: "kage::bot::stream",
                    segment = position,
                    new_message_id,
                    "a segment that never reached the screen was posted again at the end of the reply"
                ),
                None => tracing::error!(
                    target: "kage::bot::stream",
                    segment = position,
                    "a segment never reached the screen — Telegram refused every try"
                ),
            }
        }
        // The last version still not on screen after every retry: the reader
        // is left with an earlier, shorter draft. Written to the screen
        // self-check ledger (`kage::ui`).
        let lost_chars: usize = slots.iter().filter(|slot| slot.id.is_none()).map(|slot| slot.missing).sum();
        if lost_chars > 0 {
            crate::bot::ui_check::record(&crate::bot::ui_check::Anomaly::StreamTailLost {
                message_id: tail_target.or(last_message_id).unwrap_or_default(),
                missing_chars: lost_chars,
            });
        }
        // The message showing the last segment, when one does. Otherwise the
        // last message that went up — half-finished, or posted again just now:
        // a reply with anything on screen must not read as "nothing streamed",
        // or the whole reply is sent again on top of it.
        match slots.last().and_then(|slot| slot.id) {
            Some(id) => last_message_id = Some(id),
            None if last_message_id.is_none() => {
                last_message_id = slots.iter().rev().find_map(|slot| slot.id);
            }
            None => {}
        }
        // Nothing on screen: the caller sends the whole reply as a message of
        // its own next, outside the pump. A send into the wait is refused as
        // well, and then the reader gets no answer at all — so the wait is
        // over before the reply is handed back.
        if last_message_id.is_none() {
            cooldown.wait().await;
        }
        self.put_cooldown(cooldown);

        let mut segments = Vec::new();
        let mut segment_message_ids = Vec::new();
        let mut unsent_segments = Vec::new();
        for (position, slot) in slots.into_iter().enumerate() {
            match slot.id {
                Some(id) => {
                    segments.push(slot.body);
                    segment_message_ids.push(id);
                }
                None => unsent_segments.push(position),
            }
        }
        Ok(StreamedReply {
            text: if full.is_empty() { accumulated } else { format!("{prefix}{full}") },
            commentary_text: None,
            final_message_id: last_message_id,
            segments,
            segment_message_ids,
            unsent_segments,
            partial_message_ids: partial_ids,
            answer_never_streamed: false,
        })
    }

    pub async fn pump_with_reasoning(
        &self,
        reasoning: Option<Receiver<Result<String, DispatchError>>>,
        answer: Receiver<Result<String, DispatchError>>,
        reasoning_prefix: &str,
        answer_prefix: &str,
    ) -> Result<StreamedReply, DispatchError> {
        if let Some(reasoning_rx) = reasoning {
            // Shown after the reasoning: read it meanwhile (see `relay`).
            let answer = relay(answer);
            // Best-effort — a reasoning hiccup (or an empty stream) must not
            // sink the real reply, so the result is intentionally dropped.
            let _ = self.pump(reasoning_rx, reasoning_prefix).await;
            return self.pump_filtered(answer, answer_prefix, None).await;
        }
        self.pump(answer, answer_prefix).await
    }

    /// Render optional reasoning and progress as their own edited-in-place
    /// messages, then start a fresh message for the formal answer.
    ///
    /// Codex app-server labels agent messages as `commentary` or
    /// `final_answer`. Keeping those channels distinct prevents a series of
    /// progress updates from being glued directly onto the final response.
    /// Empty/broken auxiliary streams are best-effort; only the answer stream
    /// controls the dispatch result.
    pub async fn pump_with_reasoning_and_commentary(
        &self,
        reasoning: Option<Receiver<Result<String, DispatchError>>>,
        commentary: Option<Receiver<Result<String, DispatchError>>>,
        answer: Receiver<Result<String, DispatchError>>,
        reasoning_prefix: &str,
        reply_prefix: &str,
    ) -> Result<StreamedReply, DispatchError> {
        self.pump_with_reasoning_and_commentary_filtered(
            reasoning, commentary, answer, reasoning_prefix, reply_prefix, None,
        ).await
    }

    pub(crate) async fn pump_with_reasoning_and_commentary_filtered(
        &self,
        reasoning: Option<Receiver<Result<String, DispatchError>>>,
        commentary: Option<Receiver<Result<String, DispatchError>>>,
        answer: Receiver<Result<String, DispatchError>>,
        reasoning_prefix: &str,
        reply_prefix: &str,
        tokens: Option<&StrayTokens>,
    ) -> Result<StreamedReply, DispatchError> {
        // Every stream shown after another is read meanwhile (see `relay`).
        // Even a lone answer needs a reader while Telegram stalls. A CLI can
        // exit successfully before a blocked stdout reader sees its final line.
        let commentary = if reasoning.is_some() { commentary.map(relay) } else { commentary };
        let answer = relay(answer);
        // Messages an earlier stream left showing a shorter draft are still
        // on screen: they go to the caller with the answer's.
        let mut left_behind: Vec<i32> = Vec::new();
        if let Some(reasoning_rx) = reasoning {
            if let Ok(shown) = self.pump_filtered(reasoning_rx, reasoning_prefix, tokens).await {
                left_behind.extend(shown.partial_message_ids);
            }
        }
        let mut commentary_text = None;
        if let Some(commentary_rx) = commentary {
            if let Ok(shown) = self.pump_filtered(commentary_rx, reply_prefix, tokens).await {
                left_behind.extend(shown.partial_message_ids);
                if shown.final_message_id.is_some() {
                    let text = shown.text.strip_prefix(reply_prefix).unwrap_or(&shown.text);
                    commentary_text = Some(text.to_string());
                }
            }
        }
        let mut reply = match self.pump_filtered(answer, reply_prefix, tokens).await {
            Ok(reply) => reply,
            // The answer may arrive in the completion. Keep any commentary
            // and partial message IDs while the caller resolves that outcome.
            Err(DispatchError::NoOutput { .. }) if !left_behind.is_empty() || commentary_text.is_some() => {
                StreamedReply { answer_never_streamed: true, ..StreamedReply::default() }
            }
            Err(e) => return Err(e),
        };
        reply.commentary_text = commentary_text;
        for id in left_behind {
            if !reply.partial_message_ids.contains(&id) {
                reply.partial_message_ids.push(id);
            }
        }
        Ok(reply)
    }
}

/// How many chunks [`relay`] holds while the pump is busy. Tokio allocates a
/// bounded channel's slots as they fill, so the bound costs nothing until it
/// is used; it only stops a pump that never comes back from growing the
/// queue without end.
const RELAY_CAPACITY: usize = 1 << 16;

/// Read `rx` on a task of its own and hand the chunks on in order.
///
/// The pump shows its streams one after another — thinking, progress, then
/// the answer — and the last text of a message waits out a 429 however long
/// Telegram asks. Meanwhile the next stream fills up, and its producer's send
/// then waits too: for Codex that producer is the one reader serving every
/// turn and RPC, so a wait on one chat would stop all of them. The relay keeps
/// taking chunks while the pump waits.
fn relay(mut rx: Receiver<Result<String, DispatchError>>) -> Receiver<Result<String, DispatchError>> {
    let (tx, out) = tokio::sync::mpsc::channel(RELAY_CAPACITY);
    tokio::spawn(async move {
        loop {
            // Release the upstream receiver even if the producer is idle.
            let chunk = tokio::select! {
                _ = tx.closed() => break,
                next = rx.recv() => match next {
                    Some(chunk) => chunk,
                    None => break,
                },
            };
            // The pump is gone (the turn ended): stop reading.
            if tx.send(chunk).await.is_err() {
                break;
            }
        }
    });
    out
}

/// Test-only sender that records every call so other test modules can
/// drive the pump and assert on what would have been sent to TG.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    /// What this thread logs at WARN and above while the guard lives, as
    /// plain text — for tests that pin the warning a failure leaves behind.
    /// `#[tokio::test]` polls everything on the test's own thread, so the
    /// code under test logs into it.
    pub(crate) fn capture_logs() -> (CapturedLogs, tracing::subscriber::DefaultGuard) {
        let logs = CapturedLogs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    /// Buffer behind [`capture_logs`].
    #[derive(Clone, Default)]
    pub(crate) struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLogs {
        /// Everything logged since the last call.
        pub(crate) fn take(&self) -> String {
            let bytes = std::mem::take(&mut *self.0.lock().unwrap());
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Test sender — records every call so the unit / pipeline tests can
    /// assert the pump emitted the right sequence.
    #[derive(Default, Clone)]
    pub struct RecordingSender {
        pub calls: Arc<Mutex<Vec<(String, String)>>>,
        next_id: Arc<Mutex<i32>>,
    }

    impl RecordingSender {
        pub fn new() -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                next_id: Arc::new(Mutex::new(100)),
            }
        }

        pub async fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().await.clone()
        }
    }

    #[async_trait]
    impl TgSender for RecordingSender {
        async fn send_message(&self, text: &str) -> SendOutcome {
            let mut id = self.next_id.lock().await;
            let mid = *id;
            *id += 1;
            self.calls
                .lock()
                .await
                .push(("send".to_string(), text.to_string()));
            SendOutcome::Sent(mid)
        }

        async fn edit_message(&self, message_id: i32, text: &str) -> EditOutcome {
            self.calls
                .lock()
                .await
                .push((format!("edit#{message_id}"), text.to_string()));
            EditOutcome::Delivered
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::test_support::RecordingSender;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn reader_tail_drains_while_telegram_waits() {
        struct Slow(tokio::sync::Notify, tokio::sync::Notify);
        #[async_trait::async_trait]
        impl TgSender for Slow {
            async fn send_message(&self, _: &str) -> SendOutcome {
                self.0.notify_one();
                self.1.notified().await;
                SendOutcome::Sent(7)
            }
            async fn edit_message(&self, _: i32, _: &str) -> EditOutcome {
                EditOutcome::Delivered
            }
        }
        for direct in [false, true] {
            let tg = Slow(Default::default(), Default::default());
            let pump = StreamPump::new(&tg);
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let producer = async {
                tx.send(Ok("a".repeat(100))).await.unwrap();
                tg.0.notified().await;
                for i in 0..512 {
                    tx.send(Ok(format!("{i},"))).await.unwrap();
                }
                drop(tx);
                tg.1.notify_one();
            };
            let consumer = async {
                if direct {
                    pump.pump(rx, "").await
                } else {
                    pump.pump_with_reasoning_and_commentary_filtered(None, None, rx, "", "", None).await
                }
            };
            let (_, reply) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(producer, consumer)
            }).await.expect("reader blocked behind Telegram");
            assert_eq!(reply.unwrap().text, "a".repeat(100) + &(0..512).map(|i| format!("{i},")).collect::<String>());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stray_tokens_are_filtered_on_every_stream_display_path() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join("memory")).unwrap();
        std::fs::write(repo.path().join("memory/stray-words.txt"), "strip: count\n").unwrap();
        let tokens = StrayTokens::load(repo.path());

        for rules in [Some(&tokens), None] {
            let sender = RecordingSender::new();
            let pump = StreamPump::new(&sender);
            let (thinking_tx, thinking_rx) = mpsc::channel(1);
            let (progress_tx, progress_rx) = mpsc::channel(1);
            let (answer_tx, answer_rx) = mpsc::channel(4);
            thinking_tx.send(Ok("count 思考".to_string())).await.unwrap();
            progress_tx.send(Ok("count 過場".to_string())).await.unwrap();
            drop(thinking_tx);
            drop(progress_tx);

            let first = "甲".repeat(30);
            let update = "乙".repeat(30);
            let chunks = [
                format!("Count {first}"),
                format!("。count {update}"),
                "。count 收尾\n[KAGE_SPLIT]\ncount 最終".to_string(),
            ];
            let producer = tokio::spawn(async move {
                for chunk in chunks {
                    answer_tx.send(Ok(chunk)).await.unwrap();
                    tokio::time::sleep(MIN_INTERVAL + Duration::from_millis(1)).await;
                }
            });

            let result = pump.pump_with_reasoning_and_commentary_filtered(
                Some(thinking_rx), Some(progress_rx), answer_rx, "💭 ", "", rules,
            ).await.unwrap();
            producer.await.unwrap();
            let calls = sender.calls().await;
            let expected = if rules.is_some() {
                vec![
                    "💭 思考".to_string(), "過場".to_string(), first.clone(),
                    format!("{first}。{update}"), format!("{first}。{update}。收尾"), "最終".to_string(),
                ]
            } else {
                vec![
                    "💭 count 思考".to_string(), "count 過場".to_string(), format!("Count {first}"),
                    format!("Count {first}。count {update}"),
                    format!("Count {first}。count {update}。count 收尾"),
                    "count 最終".to_string(),
                ]
            };
            assert_eq!(calls.iter().map(|(_, t)| t).collect::<Vec<_>>(), expected.iter().collect::<Vec<_>>());
            assert_eq!(calls.iter().map(|(kind, _)| kind.as_str()).collect::<Vec<_>>(),
                ["send", "send", "send", "edit#102", "edit#102", "send"]);
            assert!(result.text.starts_with("Count "), "the raw stream is still used for the final reply and log");
        }
    }

    #[tokio::test]
    async fn stray_token_filter_keeps_fence_state_when_the_stream_splits() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join("memory")).unwrap();
        std::fs::write(repo.path().join("memory/stray-words.txt"), "strip: count\n").unwrap();
        let tokens = StrayTokens::load(repo.path());
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel(1);
        tx.send(Ok("count 開頭\n```\n[KAGE_SPLIT]\ncount 保留\n```\ncount 結尾".to_string())).await.unwrap();
        drop(tx);
        pump.pump_with_reasoning_and_commentary_filtered(None, None, rx, "", "", Some(&tokens)).await.unwrap();
        assert_eq!(
            sender.calls().await.into_iter().map(|(_, text)| text).collect::<Vec<_>>(),
            ["開頭\n```", "count 保留\n```\n結尾"],
        );
    }

    #[tokio::test]
    async fn stray_token_history_keeps_commentary_with_an_empty_answer_stream() {
        for with_commentary in [false, true] {
            let sender = RecordingSender::new();
            let pump = StreamPump::new(&sender);
            let (commentary_tx, commentary_rx) = mpsc::channel(1);
            let (answer_tx, answer_rx) = mpsc::channel(1);
            if with_commentary {
                commentary_tx.send(Ok("count 過場".to_string())).await.unwrap();
            }
            drop(commentary_tx);
            drop(answer_tx);

            let result = pump.pump_with_reasoning_and_commentary(
                None, Some(commentary_rx), answer_rx, "", "",
            ).await;
            if with_commentary {
                let result = result.unwrap();
                assert!(result.answer_never_streamed);
                assert_eq!(result.commentary_text.as_deref(), Some("count 過場"));
            } else {
                assert!(matches!(result, Err(DispatchError::NoOutput { .. })));
            }
        }
    }

    #[test]
    fn text_without_the_marker_is_borrowed_untouched() {
        // Runs on every throttled edit — must not allocate in the common case.
        let s = "一般回覆內容\n\n第二段";
        assert!(matches!(strip_split_markers(s), Cow::Borrowed(_)));
        assert_eq!(strip_split_markers(s), s);
    }

    #[test]
    fn marker_lines_are_removed_from_what_the_user_sees() {
        let raw = "第一部分\n\n[KAGE_SPLIT]\n\n第二部分";
        let shown = strip_split_markers(raw);
        assert!(!shown.contains("KAGE_SPLIT"), "delimiter must never reach the chat");
        assert!(shown.contains("第一部分") && shown.contains("第二部分"));
    }

    #[test]
    fn stripping_keeps_everything_else_byte_for_byte() {
        let raw = "甲\n[KAGE_SPLIT]\n乙\n";
        assert_eq!(strip_split_markers(raw), "甲\n乙\n");
        // Trailing-newline presence is preserved either way.
        let raw2 = "甲\n[KAGE_SPLIT]\n乙";
        assert_eq!(strip_split_markers(raw2), "甲\n乙");
    }

    #[test]
    fn a_marker_mentioned_inline_is_left_alone() {
        // A reply explaining the feature must not be mangled.
        let raw = "你可以放 [KAGE_SPLIT] 這個標記來分段";
        assert_eq!(strip_split_markers(raw), raw);
    }

    #[test]
    fn a_marker_with_trailing_whitespace_is_still_removed() {
        let raw = "甲\n  [KAGE_SPLIT]  \n乙";
        assert_eq!(strip_split_markers(raw), "甲\n乙");
    }

    /// Boundary guard: native model streaming uses raw Bot API HTTP inside
    /// `outbound`, so sends and edits must join the process-wide quota there.
    #[test]
    fn raw_stream_sends_and_edits_share_the_global_telegram_quota() {
        let src = include_str!("outbound.rs");
        let production = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            production.matches("tg_quota::global().acquire(").count() >= 2,
            "sendMessage and editMessageText in the raw streaming sender must both use the shared quota"
        );
    }

    #[tokio::test]
    async fn streamed_output_never_shows_the_marker_but_the_caller_still_gets_it() {
        // Split detection happens downstream on the returned text, so the
        // marker must survive in `StreamedReply.text` while never being sent.
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        tx.send(Ok("前半段內容".repeat(20))).await.unwrap();
        tx.send(Ok("\n[KAGE_SPLIT]\n".to_string())).await.unwrap();
        tx.send(Ok("後半段內容".repeat(20))).await.unwrap();
        drop(tx);

        let out = pump.pump(rx, "").await.expect("stream");

        assert!(
            out.text.contains("[KAGE_SPLIT]"),
            "the returned text must keep the marker for downstream splitting"
        );
        let calls = sender.calls().await;
        assert!(!calls.is_empty(), "the pump must have sent something");
        for (kind, sent) in calls {
            assert!(
                !sent.contains("KAGE_SPLIT"),
                "nothing sent to the transport may contain the delimiter ({kind}): {sent:?}"
            );
        }
    }

    #[tokio::test]
    async fn empty_stream_reports_the_typed_no_output_error() {
        // Typed, not a `Backend` string: `StreamingHandle::finish` has to be
        // able to tell "the stream was silent" from a real cause.
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(2);
        drop(tx); // stream immediately closes
        let result = pump.pump(rx, "").await;
        assert!(matches!(result, Err(DispatchError::NoOutput { vendor: None, .. })), "{result:?}");
        assert!(sender.calls().await.is_empty());
    }

    #[tokio::test]
    async fn single_short_chunk_under_char_threshold_still_flushes_at_close() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(2);
        tx.send(Ok("hi".into())).await.unwrap();
        drop(tx);
        let result = pump.pump(rx, "").await.unwrap();
        assert_eq!(result.text, "hi");
        // Below the throttle threshold during streaming, but the final
        // flush forces one sendMessage so the user actually sees a reply.
        let calls = sender.calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "send");
        assert_eq!(calls[0].1, "hi");
    }

    #[tokio::test]
    async fn long_first_chunk_anchors_then_edits_subsequent() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);

        // First chunk is large enough to cross MIN_CHAR_DELTA. Time
        // floor is bypassed for the very first emit so the user sees
        // an anchor message immediately.
        let big = "x".repeat(60);
        tx.send(Ok(big.clone())).await.unwrap();

        // Force the pump to actually process that chunk before we
        // queue the next one — otherwise both arrive together and we
        // skip straight to a single combined emit.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Second chunk after the time floor crosses → edit fires.
        tokio::time::sleep(MIN_INTERVAL + Duration::from_millis(50)).await;
        let next = "y".repeat(60);
        tx.send(Ok(next.clone())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        drop(tx);
        let result = pump.pump(rx, "").await.unwrap();
        assert_eq!(result.text, format!("{big}{next}"));

        let calls = sender.calls().await;
        assert!(calls.len() >= 2, "got {:?}", calls);
        assert_eq!(calls[0].0, "send");
        assert_eq!(calls[0].1, big);
        assert!(calls[1].0.starts_with("edit#"));
        assert_eq!(calls[1].1, format!("{big}{next}"));
    }

    #[tokio::test]
    async fn empty_chunks_dont_count_against_throttle() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);

        tx.send(Ok("".into())).await.unwrap();
        tx.send(Ok("".into())).await.unwrap();
        tx.send(Ok("real text".into())).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();
        assert_eq!(result.text, "real text");
        // Single flush at close — empty chunks contributed nothing.
        let calls = sender.calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "real text");
    }

    #[tokio::test]
    async fn prefix_is_included_in_every_emit() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(2);
        tx.send(Ok("body".into())).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "[tag]\n").await.unwrap();
        assert_eq!(result.text, "[tag]\nbody");
        assert_eq!(
            result.segments,
            vec!["body"],
            "segment snapshots are compared with pipeline body chunks, so the transport-only tag must not make every healthy stream look superseded"
        );
        assert_eq!(result.segment_message_ids, vec![100]);
        let calls = sender.calls().await;
        assert_eq!(calls[0].1, "[tag]\nbody");
    }

    #[tokio::test]
    async fn final_flush_emits_residual_text_below_throttle() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);

        // First emit crosses MIN_CHAR_DELTA and anchors immediately
        // (first emit bypasses the time floor).
        let big = "a".repeat(60);
        tx.send(Ok(big.clone())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Trailing bits each below 50 chars — should accumulate and get
        // flushed once on close, not before.
        tx.send(Ok("tail".into())).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();
        assert_eq!(result.text, format!("{big}tail"));

        let calls = sender.calls().await;
        // Expect at least: send(big), edit(big+tail) on close.
        let edits: Vec<_> = calls.iter().filter(|c| c.0.starts_with("edit#")).collect();
        assert!(
            !edits.is_empty(),
            "final flush must edit the residual text in; calls = {:?}",
            calls
        );
        assert_eq!(edits.last().unwrap().1, format!("{big}tail"));
    }

    #[tokio::test]
    async fn dispatch_error_propagates() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(2);
        tx.send(Err(DispatchError::Backend {
            agent: "test".into(),
            message: "boom".into(),
        }))
        .await
        .unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await;
        assert!(matches!(result, Err(DispatchError::Backend { .. })));
    }

    /// A reply cut short by an error keeps what the model had written: the
    /// part the throttle was still holding goes up before the error is
    /// handed on, whether or not a message was already showing the start.
    #[tokio::test]
    async fn a_reply_cut_short_still_shows_what_was_written() {
        let stopped = || Err(DispatchError::Timeout("test".into()));

        // Too short to have gone up by itself: posted as a message.
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        tx.send(Ok("three findings so far".into())).await.unwrap();
        tx.send(stopped()).await.unwrap();
        drop(tx);
        let result = pump.pump(rx, "").await;
        assert!(matches!(result, Err(DispatchError::Timeout(_))), "the error is still the turn's outcome");
        assert_eq!(sender.calls().await, vec![("send".to_string(), "three findings so far".to_string())]);

        // A message already shows the start: its last words are edited in.
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        let start = "a".repeat(60);
        tx.send(Ok(start.clone())).await.unwrap();
        tx.send(Ok(" and the last words".into())).await.unwrap();
        tx.send(stopped()).await.unwrap();
        drop(tx);
        let result = pump.pump(rx, "").await;
        assert!(matches!(result, Err(DispatchError::Timeout(_))));
        let calls = sender.calls().await;
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0], ("send".to_string(), start.clone()));
        assert!(calls[1].0.starts_with("edit#"), "{calls:?}");
        assert_eq!(calls[1].1, format!("{start} and the last words"));

        // Everything written is already showing: nothing more is sent.
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        tx.send(Ok(start.clone())).await.unwrap();
        tx.send(stopped()).await.unwrap();
        drop(tx);
        assert!(pump.pump(rx, "").await.is_err());
        assert_eq!(sender.calls().await.len(), 1, "one message, sent once");

        // Nothing but the tag: no message that is only a tag.
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        tx.send(stopped()).await.unwrap();
        drop(tx);
        assert!(pump.pump(rx, "[tag]\n").await.is_err());
        assert!(sender.calls().await.is_empty());
    }

    /// Cut short while a control marker was still being written: the marker
    /// is an instruction to kage, not text, and with no later update to
    /// take it down it must not be what the reply leaves on screen.
    #[tokio::test]
    async fn a_reply_cut_short_does_not_show_a_control_marker_still_being_written() {
        let stopped = || Err(DispatchError::Timeout("test".into()));
        let unfinished = ["[KAGE_REMEMBER", ": a private note"].concat();

        // Nothing but the start of a marker: nothing goes up.
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        tx.send(Ok(unfinished.clone())).await.unwrap();
        tx.send(stopped()).await.unwrap();
        drop(tx);
        assert!(pump.pump(rx, "[tag]\n").await.is_err());
        assert!(sender.calls().await.is_empty(), "{:?}", sender.calls().await);

        // Text too short to have gone up by itself, then a marker that
        // never got its closing bracket — or not even its whole opening:
        // the text goes up, the marker does not.
        for tail in [unfinished.as_str(), "[KAG"] {
            let sender = RecordingSender::new();
            let pump = StreamPump::new(&sender);
            let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
            tx.send(Ok(format!("noted\n{tail}"))).await.unwrap();
            tx.send(stopped()).await.unwrap();
            drop(tx);
            assert!(pump.pump(rx, "").await.is_err());
            assert_eq!(
                sender.calls().await,
                vec![("send".to_string(), "noted\n".to_string())],
                "cut off at {tail:?}"
            );
        }

        // A finished marker with no line after it is dropped as it always is.
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        tx.send(Ok(format!("noted\n{unfinished}]"))).await.unwrap();
        tx.send(stopped()).await.unwrap();
        drop(tx);
        assert!(pump.pump(rx, "").await.is_err());
        assert_eq!(sender.calls().await, vec![("send".to_string(), "noted\n".to_string())]);

        // An update had already put the start of the marker up: it is taken
        // down again.
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        let start = "a".repeat(60);
        tx.send(Ok(format!("{start}\n{unfinished}"))).await.unwrap();
        tx.send(stopped()).await.unwrap();
        drop(tx);
        assert!(pump.pump(rx, "").await.is_err());
        let calls = sender.calls().await;
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0], ("send".to_string(), format!("{start}\n{unfinished}")));
        assert!(calls[1].0.starts_with("edit#"), "{calls:?}");
        assert_eq!(calls[1].1, format!("{start}\n"));

        // A line that only mentions a marker is text, and stays.
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        let mention = ["a line with [KAGE_", "SPLIT] in the middle of it"].concat();
        tx.send(Ok(mention.clone())).await.unwrap();
        tx.send(stopped()).await.unwrap();
        drop(tx);
        assert!(pump.pump(rx, "").await.is_err());
        assert_eq!(sender.calls().await, vec![("send".to_string(), mention)]);
    }

    /// The message was showing nothing but the start of a control marker
    /// when the reply was cut short. No text of the reply is there to put
    /// in its place and an edit cannot leave a message empty, so an ellipsis
    /// stands in: the marker does not stay.
    #[tokio::test]
    async fn a_reply_cut_short_takes_down_a_marker_that_was_all_its_message_showed() {
        let stopped = || Err(DispatchError::Timeout("test".into()));
        let unfinished = format!("[KAGE_REMEMBER: {}", "n".repeat(60));
        for (prefix, left) in [("[tag]\n", "[tag]\n…"), ("", "…")] {
            let sender = RecordingSender::new();
            let pump = StreamPump::new(&sender);
            let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
            tx.send(Ok(unfinished.clone())).await.unwrap();
            tx.send(stopped()).await.unwrap();
            drop(tx);
            assert!(pump.pump(rx, prefix).await.is_err());
            let calls = sender.calls().await;
            assert_eq!(calls.len(), 2, "{calls:?}");
            assert_eq!(calls[0], ("send".to_string(), format!("{prefix}{unfinished}")));
            assert!(calls[1].0.starts_with("edit#"), "{calls:?}");
            assert_eq!(calls[1].1, left);
        }
    }

    #[tokio::test]
    async fn reasoning_then_answer_makes_two_messages() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);

        let (rtx, rrx) = mpsc::channel::<Result<String, DispatchError>>(2);
        rtx.send(Ok("thinking hard".into())).await.unwrap();
        drop(rtx);
        let (atx, arx) = mpsc::channel::<Result<String, DispatchError>>(2);
        atx.send(Ok("the answer".into())).await.unwrap();
        drop(atx);

        let result = pump
            .pump_with_reasoning(Some(rrx), arx, "💭 ", "[tag]\n")
            .await
            .unwrap();
        assert_eq!(result.text, "[tag]\nthe answer");

        let sends: Vec<_> = sender.calls().await.into_iter().filter(|c| c.0 == "send").collect();
        assert_eq!(sends.len(), 2, "expected a reasoning message then an answer message");
        assert_eq!(sends[0].1, "💭 thinking hard");
        assert_eq!(sends[1].1, "[tag]\nthe answer");
    }

    #[tokio::test]
    async fn commentary_is_one_readable_message_before_the_final_answer() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);

        let (ctx, crx) = mpsc::channel::<Result<String, DispatchError>>(4);
        ctx.send(Ok("first progress update\n\nsecond progress update".into()))
            .await
            .unwrap();
        drop(ctx);
        let (atx, arx) = mpsc::channel::<Result<String, DispatchError>>(2);
        atx.send(Ok("formal answer".into())).await.unwrap();
        drop(atx);

        let result = pump
            .pump_with_reasoning_and_commentary(
                None,
                Some(crx),
                arx,
                "💭 ",
                "[tag]\n",
            )
            .await
            .unwrap();

        assert_eq!(result.text, "[tag]\nformal answer");
        let sends: Vec<_> = sender
            .calls()
            .await
            .into_iter()
            .filter(|c| c.0 == "send")
            .collect();
        assert_eq!(sends.len(), 2, "commentary and final must not be glued together");
        assert_eq!(
            sends[0].1,
            "[tag]\nfirst progress update\n\nsecond progress update"
        );
        assert_eq!(sends[1].1, "[tag]\nformal answer");
    }

    #[tokio::test]
    async fn no_reasoning_makes_single_answer_message() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (atx, arx) = mpsc::channel::<Result<String, DispatchError>>(2);
        atx.send(Ok("just answer".into())).await.unwrap();
        drop(atx);

        let result = pump.pump_with_reasoning(None, arx, "💭 ", "").await.unwrap();
        assert_eq!(result.text, "just answer");
        let sends: Vec<_> = sender.calls().await.into_iter().filter(|c| c.0 == "send").collect();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].1, "just answer");
    }

    #[tokio::test]
    async fn empty_reasoning_is_swallowed_answer_still_sends() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (rtx, rrx) = mpsc::channel::<Result<String, DispatchError>>(2);
        drop(rtx); // reasoning closes with zero chunks
        let (atx, arx) = mpsc::channel::<Result<String, DispatchError>>(2);
        atx.send(Ok("answer survives".into())).await.unwrap();
        drop(atx);

        let result = pump
            .pump_with_reasoning(Some(rrx), arx, "💭 ", "")
            .await
            .unwrap();
        assert_eq!(result.text, "answer survives");
    }


    #[test]
    fn the_adapter_never_withdraws_text_it_already_showed() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        for gone in [
            "revision::diff_segments(",
            "revision::render_changes(",
            "stream_was_superseded(",
        ] {
            assert!(
                !body.contains(gone),
                "`{gone}` is back — that path exists to present text as \
                 replaced, and the screen is append-only now"
            );
        }
        // Cleanup survives: making a message say what it always meant.
        assert!(
            body.contains("expand_mention_placeholders("),
            "mention expansion still has to run after the stream"
        );
    }

    #[test]
    fn every_kage_marker_line_is_stripped_while_streaming() {
        let raw = "先講結論。\n[KAGE_SCHEDULE: in=50m, do=回來收結果]\n然後是理由。\n                   [KAGE_REMEMBER: 設定已更新]\n[KAGE_SEND_FILE:/tmp/a.png]\n[KAGE_STEPS: file=steps/demo.yaml]\n收尾。";
        let out = strip_split_markers(raw);
        assert!(!out.contains("[KAGE_"), "系統標記不該出現在使用者眼前: {out}");
        assert!(out.contains("先講結論") && out.contains("收尾"), "內容不能被誤刪: {out}");
    }

    #[test]
    fn a_marker_mentioned_inside_a_sentence_is_content_not_control() {
        let raw = "我剛剛排了一個 50 分鐘後的 [KAGE_SCHEDULE]，重啟後還在嗎？";
        assert_eq!(strip_split_markers(raw), raw);
    }

    #[test]
    fn text_without_markers_is_not_copied() {
        // 這條在每次節流編輯都會跑，不該為了沒有標記的文字配置記憶體。
        let raw = "一般回覆";
        assert!(matches!(strip_split_markers(raw), std::borrow::Cow::Borrowed(_)));
    }
    #[test]
    fn unchanged_stream_is_not_stale() {
        // The overwhelmingly common case. Must not trigger a pointless edit
        // on every single streamed turn.
        assert!(!stream_text_is_stale(Some("demo1 適合長期持有"), "demo1 適合長期持有"));
    }

    #[test]
    fn reviewer_rewrite_makes_the_stream_stale() {
        let streamed = "這本書大概要等一兩週，分館可以試試看…";
        let after_review = "這個比較適合去 [閱讀] thread 問，要我幫你轉一下嗎？";
        assert!(stream_text_is_stale(Some(streamed), after_review));
    }

    #[test]
    fn marker_stripping_makes_the_stream_stale() {
        // The pump streams KAGE_REMEMBER / KAGE_SEND_FILE lines raw; the
        // cleaned reply drops them. Same invariant, different cause.
        let streamed = "好的\n[KAGE_REMEMBER: 8/10 交件]";
        assert!(stream_text_is_stale(Some(streamed), "好的"));
    }

    #[test]
    fn batch_path_is_never_stale() {
        // Nothing was streamed → the adapter sends the final text itself.
        assert!(!stream_text_is_stale(None, "anything at all"));
    }

    /// Guard for the **call site**, not the predicate.
    ///
    /// The bug was never in a helper — it was that nothing downstream of the
    /// pump asked whether the screen still matched. A predicate with green
    /// unit tests and no caller is exactly the false guard described in
    /// `.claude/CLAUDE.md`; assert on the consumer.
    #[test]
    fn the_teloxide_adapter_actually_consults_staleness() {
        let src = include_str!("teloxide_runner.rs");
        let tests_start = src.find("#[cfg(test)]").unwrap_or(src.len());
        let body = &src[..tests_start];
        assert!(
            body.contains("|| stream_text_stale"),
            "the post-stream edit condition must include stream_text_stale — \
             without it a reviewer-rewritten body never reaches TG and the user \
             reads the pre-review text while the log records the corrected one"
        );
    }

    /// The pipeline must actually compute the flag from the pump's output.
    /// Hard-coding `stream_text_stale: false` would leave every test above
    /// green while the mechanism stayed inert.
    #[test]
    fn the_pipeline_computes_staleness_from_the_streamed_body() {
        let src = include_str!("pipeline.rs");
        let tests_start = src.find("#[cfg(test)]").unwrap_or(src.len());
        let body = &src[..tests_start];
        assert_eq!(
            body.matches("stream_text_is_stale(").count(),
            1,
            "the pipeline must call the staleness predicate exactly once"
        );
        let call = body
            .find("stream_text_is_stale(")
            .expect("checked above");
        // A fixed window rather than "up to the first `)`" — the first paren in
        // the argument list belongs to `as_deref()`, so that cut the args off
        // before the thing being asserted. Counted in CHARS: the window landed
        // mid-codepoint once the surrounding Chinese comments moved.
        let args: String = body[call..].chars().take(200).collect();
        assert!(
            args.contains("streamed_body.as_deref()"),
            "staleness must be derived from the body the pump actually put on \
             screen; a hard-coded `false` leaves the mechanism inert while every \
             other test stays green"
        );
        assert!(
            !body.contains("stream_text_stale: false,\n        findings"),
            "the streaming Reply must carry the computed flag, not a literal"
        );
    }
}
#[cfg(test)]
mod split_live_tests {
    use super::test_support::RecordingSender;
    use super::*;
    use crate::bot::dispatcher::DispatchError;
    use tokio::sync::mpsc;

    fn marker() -> &'static str {
        crate::bot::tg_sender::SPLIT_MARKER
    }

    #[test]
    fn a_marker_still_arriving_is_not_a_boundary() {
        // The line has no newline yet — it could still turn out to be a
        // sentence that merely starts the same way. Splitting on a guess cuts
        // a message mid-word, and that is visible forever.
        let partial = format!("前面\n{}", marker());
        assert_eq!(find_split_boundary(&partial), None);
    }

    #[test]
    fn a_terminated_marker_line_is_a_boundary() {
        let buf = format!("前面\n{}\n後面", marker());
        let (cut, resume) = find_split_boundary(&buf).expect("完整的標記行要算邊界");
        assert_eq!(&buf[..cut], "前面\n");
        assert_eq!(&buf[resume..], "後面");
    }

    #[test]
    fn text_that_merely_mentions_the_marker_is_not_a_boundary() {
        let buf = format!("你可以用 {} 來分段。\n", marker());
        assert_eq!(
            find_split_boundary(&buf),
            None,
            "整行等於標記才算，句子裡提到不算"
        );
    }

    #[test]
    fn mention_cleanup_keeps_the_placeholder_intact_at_every_size_cut() {
        let token = "{{mention:tester}}";
        for overlap in 1..token.len() {
            let text = "x".repeat(3500 - overlap);
            let full = format!("{text}{token}!");
            // The next delta may contain only one character past the limit.
            assert_eq!(size_boundary(&full[..3501]), Some(text.len()), "overlap {overlap}");
            assert_eq!(size_boundary(&full), Some(text.len()), "overlap {overlap}");
        }
        let complete = format!("{}{token}!", "x".repeat(3500 - token.len()));
        assert_eq!(size_boundary(&complete), Some(3500));
        // A malformed placeholder must never produce a zero-length split.
        let unfinished = "{{mention:".to_owned() + &"x".repeat(3500);
        assert_eq!(size_boundary(&unfinished), Some(3500));
        let ordinary = "x".repeat(3492) + "{{other:key}}";
        assert_eq!(size_boundary(&ordinary), Some(3500));
    }

    #[test]
    fn mention_cleanup_preserves_the_preferred_nearby_line_break() {
        for distance in [255, 256] {
            let line = 3500 - distance;
            let text = "x".repeat(line - 1) + "\n" + &"x".repeat(distance + 1);
            let expected = if distance == 255 { line } else { 3500 };
            assert_eq!(size_boundary(&text), Some(expected));
        }
    }

    // ---- Which on-screen message shows which chunk ----

    #[test]
    fn chunks_pair_with_segments_one_to_one_when_the_counts_match() {
        let chunks = vec!["甲".to_string(), "乙".to_string()];
        let got = pair_chunks_with_segments(&[100, 101], &chunks);
        assert_eq!(got, vec![(0, 100, &chunks[0]), (1, 101, &chunks[1])]);
    }

    /// A progress sentence became message 100; the reply proper is 101 and 102.
    /// Pairing from the front would overwrite the progress sentence with 甲.
    #[test]
    fn a_leading_progress_message_is_skipped_not_overwritten() {
        let chunks = vec!["甲".to_string(), "乙".to_string()];
        let got = pair_chunks_with_segments(&[100, 101, 102], &chunks);
        assert_eq!(got, vec![(1, 101, &chunks[0]), (2, 102, &chunks[1])]);
        assert!(
            got.iter().all(|(index, _, _)| *index != 0),
            "第一則是過場話，也是唯一帶 agent 標籤的那則；正文的 chunk 不能配到它"
        );
    }

    #[test]
    fn fewer_segments_than_chunks_pairs_from_the_front_as_before() {
        // The post-turn auto-split can find a break the pump never saw.
        let chunks = vec!["甲".to_string(), "乙".to_string()];
        assert_eq!(pair_chunks_with_segments(&[100], &chunks), vec![(0, 100, &chunks[0])]);
        assert!(pair_chunks_with_segments(&[], &chunks).is_empty());
    }

    /// 呼叫端守衛：配對函式寫對了，runner 還在用自己的 zip 就等於沒有。
    /// runner 經 `plan_after_stream` 配對（它從尾端對齊，見下面的行為測試）。
    #[test]
    fn the_runner_pairs_chunks_through_the_shared_function() {
        let src = include_str!("teloxide_runner.rs");
        let needle = ["plan_after", "_stream("].concat();
        assert!(src.contains(&needle), "teloxide_runner 沒有呼叫 {needle}…)");
        let private_zip = [".zip(split_", "chunks.iter())"].concat();
        assert!(
            !src.contains(&private_zip),
            "runner 又自己從頭 zip 了 —— 過場話自成一則時會錯位一格"
        );
    }

    // ---- What the adapter still does once a streamed reply is final ----

    /// The reported shape: the first segment has a mention, the second never
    /// reached the screen. Pairing from the end would write the second
    /// chunk over the first segment's message, so nothing is rewritten — and
    /// nothing resent, those are the calls Telegram kept refusing.
    #[test]
    fn nothing_is_rewritten_or_resent_while_a_segment_is_missing() {
        let chunks = vec!["甲 {{mention:partner}}".to_string(), "乙".to_string()];
        for whole_needs_rewrite in [false, true] {
            let after = plan_after_stream(&[100], &[1], &chunks[..1], &chunks, whole_needs_rewrite, true);
            assert_eq!(after.rewrite, StreamRewrite::Nothing);
            assert!(!after.send_continuations, "有缺段時不能再送一次續段");
        }
        // Every segment missing: still no whole-message rewrite.
        let after = plan_after_stream(&[], &[0, 1], &[], &chunks, true, true);
        assert_eq!(after, AfterStream { rewrite: StreamRewrite::Nothing, send_continuations: false });
    }

    /// Every segment on screen: each is rewritten with its own chunk, paired
    /// from the end, and none is sent again — the pump already posted them.
    #[test]
    fn a_live_split_reply_is_rewritten_segment_by_segment_and_never_resent() {
        let chunks = vec!["甲".to_string(), "乙".to_string()];
        let posted = vec!["progress".to_string(), "甲".to_string(), "乙".to_string()];
        let after = plan_after_stream(&[100, 101, 102], &[], &posted, &chunks, true, true);
        assert_eq!(after.rewrite, StreamRewrite::Segments(vec![(1, 101, &chunks[0]), (2, 102, &chunks[1])]));
        assert!(!after.send_continuations, "pump 已經分則送出，再送續段會每段出現兩次");
    }

    #[test]
    fn mention_cleanup_requires_an_exact_posted_suffix_and_matching_ids() {
        let posted = vec!["progress".to_string(), "answer".to_string()];
        let ids = [100, 101];
        let skip = AfterStream { rewrite: StreamRewrite::Nothing, send_continuations: false };
        // A missing receipt must not transfer the answer to the progress id.
        assert_eq!(plan_after_stream(&[], &[], &posted, &posted, true, true), skip);
        assert_eq!(plan_after_stream(&ids[..1], &[], &posted, &posted[1..], true, true), skip);
        assert_eq!(plan_after_stream(&ids, &[], &posted[1..], &posted[1..], true, true), skip);
        // A final answer can have more segments, or differ in only one.
        assert_eq!(plan_after_stream(&ids[..1], &[], &posted[..1], &posted, true, true), skip);
        assert_eq!(plan_after_stream(&ids, &[], &posted, &posted[..1], true, true), skip);
    }

    /// Nothing split live: the one streamed message is rewritten whole only
    /// when it needs it, and the continuations go out when there are any.
    #[test]
    fn a_reply_that_did_not_split_live_is_rewritten_whole_when_needed() {
        let chunks = vec!["甲".to_string(), "乙".to_string()];
        assert_eq!(
            plan_after_stream(&[], &[], &[], &chunks, true, true),
            AfterStream { rewrite: StreamRewrite::Whole, send_continuations: true }
        );
        assert_eq!(
            plan_after_stream(&[], &[], &[], &chunks, false, false),
            AfterStream { rewrite: StreamRewrite::Nothing, send_continuations: false }
        );
    }


    #[test]
    fn a_marker_glued_to_the_end_of_a_sentence_is_still_a_boundary() {
        let buf = format!("我先去查一下，馬上回你。{}\n\n正文", marker());
        let (cut, resume) = find_split_boundary(&buf).expect("黏在句尾的標記也要算邊界");
        assert_eq!(&buf[..cut], "我先去查一下，馬上回你。", "句子留給前一則");
        assert_eq!(&buf[resume..], "\n正文");
    }

    #[test]
    fn a_glued_marker_is_taken_off_the_screen_but_its_sentence_stays() {
        let raw = format!("我先去查一下，馬上回你。{}\n正文", marker());
        assert_eq!(strip_split_markers(&raw), "我先去查一下，馬上回你。\n正文");
        // Still arriving — no newline yet. The throttled edit must not show it.
        let partial = format!("我先去查一下，馬上回你。{}", marker());
        assert_eq!(strip_split_markers(&partial), "我先去查一下，馬上回你。");
    }

    /// The other half of the rule: talking *about* the marker is content.
    /// Every mention on record is followed by punctuation, a quote or a
    /// backtick — none ends its line with the bare marker.
    #[test]
    fn mentions_that_do_not_end_the_line_are_still_content() {
        for line in [
            format!("你可以放 {} 這個標記來分段\n", marker()),
            format!("回來把正文第一行寫成 `{}`。\n", marker()),
            format!("變成「…馬上回你。{}」\n", marker()),
            format!("標記是 `{}`\n", marker()),
        ] {
            assert_eq!(find_split_boundary(&line), None, "{line:?}");
            assert_eq!(strip_split_markers(&line), line.as_str(), "{line:?}");
        }
    }

    /// Simulate a progress sentence through the real pump,
    /// then a reply that opens with the marker, with no newline in between.
    #[tokio::test]
    async fn a_reply_that_opens_with_the_marker_after_glued_text_never_shows_it() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);

        tx.send(Ok("我先比對兩份範例目錄，整理出檔案內容不同的項目，馬上回你。".to_string()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send(Ok(format!("{}\n\n{}", marker(), "兩個範例的差異。".repeat(10))))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        for (kind, text) in sender.calls().await {
            assert!(
                !text.contains("KAGE_SPLIT"),
                "標記上了螢幕（{kind}）：{text:?}"
            );
        }
        assert_eq!(result.segments.len(), 2, "過場話一則、正文一則，得到 {:?}", result.segments);
        assert!(result.segments[0].ends_with("馬上回你。"));
        // The blank line after the marker rides along as a leading newline, as
        // it does for every ordinary split; Telegram trims it on display.
        assert!(
            result.segments[1].trim_start().starts_with("兩個範例的差異。"),
            "{:?}",
            result.segments[1]
        );
    }

    #[tokio::test]
    async fn a_marker_closes_the_message_and_opens_the_next() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);

        tx.send(Ok(format!("{}\n{}\n", "第一段".repeat(20), marker())))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send(Ok("第二段".repeat(20))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        assert_eq!(result.segments.len(), 2, "標記要當成訊息邊界，得到 {:?}", result.segments);
        assert!(result.segments[0].starts_with("第一段"));
        assert!(result.segments[1].starts_with("第二段"));
        assert_eq!(result.segment_message_ids, vec![100, 101]);
        assert!(
            !result.segments.iter().any(|s| s.contains("KAGE_SPLIT")),
            "標記本身不能出現在畫面上"
        );

        // Two anchors, not one message edited twice.
        let sends = sender
            .calls()
            .await
            .into_iter()
            .filter(|(kind, _)| kind == "send")
            .count();
        assert_eq!(sends, 2, "第二段要是新的一則，不是把第一則改掉");
    }

    #[tokio::test]
    async fn a_reply_without_markers_stays_one_message() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        tx.send(Ok("沒有標記的一段話".repeat(10))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();
        assert_eq!(result.segments.len(), 1, "沒有標記就不該分則");
    }

    #[tokio::test]
    async fn consecutive_markers_do_not_post_an_empty_message() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        let m = marker();
        tx.send(Ok(format!("{}\n{m}\n{m}\n{}", "甲".repeat(60), "乙".repeat(60))))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();
        assert_eq!(result.segments.len(), 2, "連續兩個標記不該生出空訊息");
        assert!(result.segments.iter().all(|s| !s.trim().is_empty()));
    }

    #[tokio::test]
    async fn a_trailing_marker_does_not_send_an_empty_message_or_forget_the_last_anchor() {
        let sender = RecordingSender::new();
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        let m = marker();
        tx.send(Ok(format!("{}\n{m}\n", "完整的一段".repeat(20))))
            .await
            .unwrap();
        drop(tx);

        let result = pump.pump(rx, "[agent#model/high/4]\n").await.unwrap();
        assert_eq!(result.segments.len(), 1);
        assert!(
            result.final_message_id.is_some(),
            "最後一個 marker 後沒有文字時，仍要記得剛送出的那則；否則下游會把整篇再送一次"
        );
        let calls = sender.calls().await;
        assert_eq!(
            calls.iter().filter(|(kind, _)| kind == "send").count(),
            1,
            "結尾 marker 不能再嘗試送一則空訊息"
        );
        assert!(calls.iter().all(|(_, text)| !text.trim().is_empty()));
    }

    #[test]
    fn the_adapter_does_not_resend_what_the_pump_already_posted() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let code: String = body
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<String>()
            .split_whitespace()
            .collect();
        let plan = ["stream::plan_after", "_stream(&streamed_segment_ids,&streamed_unsent,&streamed_segments,&split_chunks,"].concat();
        assert!(code.contains(&plan), "回合後的改寫與續段要照 plan_after_stream 的決定（帶段落 id 和缺段）");
        let decided = ["matchafter_stream.", "rewrite{"].concat();
        assert!(code.contains(&decided), "改寫要照決定的結果分支");
        // 自己配對或自己判斷缺段，就繞過了那個決定：缺段時會把一段的字寫進另一段。
        let pairing = ["pair_chunks_with", "_segments("].concat();
        assert!(!code.contains(&pairing), "轉接器不能自己配對段落");
        // live split 的 mention 後處理要用每一段自己的 message id；只留 final
        // id 會把最後一段覆寫成第一段。
        let per_segment = ["StreamRewrite::Segments(pairs)=>{for(index,mid,chunk)in", "pairs{"].concat();
        assert!(code.contains(&per_segment) && code.contains("MessageId(mid)"));
        // 續段只在決定說要送時送：pump 已經分則送出、或有缺段，都不能再送一次。
        let resend = ["ifafter_stream.send_", "continuations{letmore=send_split_continuation_chunks("].concat();
        assert!(code.contains(&resend), "續段要照 plan_after_stream 的決定送");
    }
}

/// Telegram answering an edit with 429: the pump must wait and send it again,
/// and never count an edit that did not land as shown.
#[cfg(test)]
mod rate_limit_tests {
    use super::*;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Mutex;
    use tokio::sync::mpsc;
    // tokio's clock, so a test on a paused runtime measures the waits it
    // skipped; on a running one it is the ordinary clock.
    use tokio::time::Instant;

    /// Fake Telegram that refuses chosen edits and sends. `screen` is what
    /// each message shows; an edit only changes it when it is delivered.
    struct ScriptedSender {
        /// Outcome of the n-th edit call (0-based); unlisted calls land.
        script: HashMap<usize, EditOutcome>,
        /// Outcome of the n-th send call (0-based) that is not posted;
        /// unlisted calls are posted.
        send_script: HashMap<usize, SendOutcome>,
        edits: Mutex<Vec<(Instant, i32, String)>>,
        sends: Mutex<Vec<Instant>>,
        screen: Mutex<BTreeMap<i32, String>>,
        next_id: Mutex<i32>,
    }

    impl ScriptedSender {
        fn new(script: &[(usize, EditOutcome)]) -> Self {
            Self {
                script: script.iter().copied().collect(),
                send_script: HashMap::new(),
                edits: Mutex::new(Vec::new()),
                sends: Mutex::new(Vec::new()),
                screen: Mutex::new(BTreeMap::new()),
                next_id: Mutex::new(100),
            }
        }

        fn refusing_sends(mut self, refused: &[usize]) -> Self {
            self.send_script.extend(refused.iter().map(|&n| (n, SendOutcome::Failed)));
            self
        }

        /// The n-th send calls (0-based) answered with a 429.
        fn limiting_sends(mut self, limited: &[(usize, Duration)]) -> Self {
            self.send_script
                .extend(limited.iter().map(|&(n, wait)| (n, SendOutcome::RetryAfter(wait))));
            self
        }

        /// When each send was tried, refused ones included.
        fn send_times(&self) -> Vec<Instant> {
            self.sends.lock().unwrap().clone()
        }

        /// What the reader sees, message by message.
        fn screen(&self) -> Vec<String> {
            self.screen.lock().unwrap().values().cloned().collect()
        }

        fn edit_times(&self) -> Vec<Instant> {
            self.edits.lock().unwrap().iter().map(|(at, _, _)| *at).collect()
        }
    }

    #[async_trait]
    impl TgSender for ScriptedSender {
        async fn send_message(&self, text: &str) -> SendOutcome {
            let n = {
                let mut sends = self.sends.lock().unwrap();
                sends.push(Instant::now());
                sends.len() - 1
            };
            if let Some(refused) = self.send_script.get(&n) {
                return *refused;
            }
            let mut next = self.next_id.lock().unwrap();
            let mid = *next;
            *next += 1;
            self.screen.lock().unwrap().insert(mid, text.to_string());
            SendOutcome::Sent(mid)
        }

        async fn edit_message(&self, message_id: i32, text: &str) -> EditOutcome {
            let n = {
                let mut edits = self.edits.lock().unwrap();
                edits.push((Instant::now(), message_id, text.to_string()));
                edits.len() - 1
            };
            let outcome = self.script.get(&n).copied().unwrap_or(EditOutcome::Delivered);
            if outcome == EditOutcome::Delivered {
                self.screen.lock().unwrap().insert(message_id, text.to_string());
            }
            outcome
        }
    }

    fn limited(ms: u64) -> EditOutcome {
        EditOutcome::RetryAfter(Duration::from_millis(ms))
    }

    /// The reported case: the edit carrying the last of the reply got a 429
    /// and was dropped, so the message stayed at an earlier, shorter draft.
    #[tokio::test]
    async fn a_rate_limited_final_edit_is_sent_again_after_the_wait() {
        let sender = ScriptedSender::new(&[(0, limited(300))]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let head = "a".repeat(60);
        tx.send(Ok(head.clone())).await.unwrap();
        tx.send(Ok("最後一句".into())).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        assert_eq!(
            sender.screen(),
            vec![format!("{head}最後一句")],
            "a 429 on the final edit must not leave the message cut short"
        );
        assert_eq!(result.segments, vec![format!("{head}最後一句")]);
        let times = sender.edit_times();
        assert_eq!(times.len(), 2, "one refused edit, one resend");
        assert!(
            times[1].duration_since(times[0]) >= Duration::from_millis(300),
            "the resend must wait out retry_after, or it is refused again"
        );
    }

    /// A `[KAGE_SPLIT]` closes a message with one last edit; nothing edits
    /// that message afterwards, so a dropped close loses its tail for good.
    #[tokio::test]
    async fn a_segment_closed_by_a_split_is_finished_after_a_429() {
        let sender = ScriptedSender::new(&[(0, limited(10))]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let first = "a".repeat(60);
        let second = "c".repeat(60);
        tx.send(Ok(first.clone())).await.unwrap();
        tx.send(Ok(format!("第一段結尾\n[KAGE_SPLIT]\n{second}"))).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        assert_eq!(
            sender.screen(),
            vec![format!("{first}第一段結尾"), second.clone()],
            "the first message must end with its own last sentence"
        );
        assert_eq!(result.segments, vec![format!("{first}第一段結尾"), second]);
    }

    /// A throttled mid-stream edit that does not land must not count as
    /// shown: the final flush compares lengths, and a dropped edit marked as
    /// sent made it believe the screen was already complete.
    #[tokio::test]
    async fn a_mid_stream_edit_that_did_not_land_is_carried_by_the_final_flush() {
        for refused in [limited(10), EditOutcome::Failed] {
            let sender = std::sync::Arc::new(ScriptedSender::new(&[(0, refused)]));
            let pump = StreamPump::new(&*sender);
            let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
            let first = "a".repeat(60);
            let rest = "b".repeat(60);
            let (a, b, watch) = (first.clone(), rest.clone(), sender.clone());
            let producer = tokio::spawn(async move {
                tx.send(Ok(a)).await.unwrap();
                // Count the throttle from the anchor, not from the send:
                // a slow pump must not turn the mid-stream edit into the
                // final flush and test that instead.
                wait_until(|| watch.screen().len() == 1, "the anchor").await;
                tokio::time::sleep(MIN_INTERVAL + Duration::from_millis(100)).await;
                tx.send(Ok(b)).await.unwrap();
                // Close the stream only after the mid-stream edit was tried,
                // so edit #0 is that one and nothing newer follows it.
                wait_until(|| !watch.edit_times().is_empty(), "a mid-stream edit").await;
            });

            let result = pump.pump(rx, "").await.unwrap();
            producer.await.unwrap();

            assert_eq!(
                sender.edit_times().len(),
                2,
                "{refused:?}: the refused mid-stream edit, then the final flush"
            );
            assert_eq!(
                sender.screen(),
                vec![format!("{first}{rest}")],
                "{refused:?}: the final flush must send what the refused edit carried"
            );
            assert_eq!(result.text, format!("{first}{rest}"));
        }
    }

    async fn wait_until(done: impl Fn() -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "the pump never produced {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Bounded: a chat that keeps refusing cannot hold the turn forever.
    /// Finishing the message and the resend at the end of the reply get
    /// `MAX_EDIT_ATTEMPTS` tries each, then the segment is reported unsent.
    #[tokio::test]
    async fn finishing_a_message_is_given_up_after_the_attempt_limit() {
        let script: Vec<(usize, EditOutcome)> = (0..20).map(|n| (n, limited(1))).collect();
        let refused: Vec<(usize, Duration)> = (1..20).map(|n| (n, Duration::from_millis(1))).collect();
        let sender = ScriptedSender::new(&script).limiting_sends(&refused);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok("tail".into())).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await;

        let result = result.expect("giving up on a message must not fail the reply");
        // Everything after the anchor went into getting that one segment up.
        let tries = sender.edit_times().len() + sender.send_times().len() - 1;
        assert_eq!(tries, 2 * MAX_EDIT_ATTEMPTS);
        assert_eq!(result.unsent_segments, vec![0]);
    }

    /// Nothing reached the screen and the last try got a 429: the caller
    /// sends the whole reply as a message of its own next, so the pump hands
    /// back a chat that takes calls again — a send into the wait is refused
    /// too, and then the reader gets no answer at all.
    /// Paused clock: the ten minutes pass without being waited.
    #[tokio::test(start_paused = true)]
    async fn a_reply_with_nothing_on_screen_is_handed_back_after_the_wait() {
        let asked = Duration::from_secs(600);
        let refused: Vec<(usize, Duration)> = (0..20).map(|n| (n, asked)).collect();
        let sender = ScriptedSender::new(&[]).limiting_sends(&refused);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("答".repeat(30))).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();
        let returned = Instant::now();

        assert_eq!(result.final_message_id, None, "every try was refused");
        assert_eq!(result.unsent_segments, vec![0]);
        let last_try = *sender.send_times().last().unwrap();
        assert!(
            returned.duration_since(last_try) >= asked,
            "handed back {:?} after the last 429, inside the wait",
            returned.duration_since(last_try)
        );
    }

    /// Something is on screen: the pump does not wait for the caller. What
    /// follows edits those messages, or waits out the cooldown itself.
    #[tokio::test(start_paused = true)]
    async fn a_reply_on_screen_is_handed_back_without_waiting() {
        let asked = Duration::from_secs(600);
        // The anchor lands; the last edit and its resends are refused.
        let script: Vec<(usize, EditOutcome)> =
            (0..20).map(|n| (n, EditOutcome::RetryAfter(asked))).collect();
        let refused: Vec<(usize, Duration)> = (1..20).map(|n| (n, asked)).collect();
        let sender = ScriptedSender::new(&script).limiting_sends(&refused);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok("tail".into())).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();
        let returned = Instant::now();

        assert_eq!(result.final_message_id, Some(100), "the half-finished anchor is on screen");
        let last_try = *sender.send_times().last().unwrap();
        assert!(
            returned.duration_since(last_try) < asked,
            "the pump waited {:?} although something is on screen",
            returned.duration_since(last_try)
        );
    }

    /// A segment whose last edit never lands goes up again in full, under the
    /// half-finished message, and the segment points at the new message.
    #[tokio::test]
    async fn a_segment_whose_close_never_lands_is_posted_again_in_full() {
        let sender = ScriptedSender::new(&[(0, EditOutcome::Failed)]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let first = "a".repeat(60);
        let second = "c".repeat(60);
        tx.send(Ok(first.clone())).await.unwrap();
        tx.send(Ok(format!("第一段結尾\n[KAGE_SPLIT]\n{second}"))).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        let whole = format!("{first}第一段結尾");
        assert_eq!(
            sender.screen(),
            vec![first, whole.clone(), second.clone()],
            "the half-finished message stays; the whole segment follows it"
        );
        assert_eq!(result.segments, vec![whole, second]);
        assert_eq!(result.segment_message_ids, vec![101, 102]);
    }

    /// The same for the final flush: the reply ends on a message that shows
    /// all of it.
    #[tokio::test]
    async fn a_last_edit_that_never_lands_is_posted_again_in_full() {
        let sender = ScriptedSender::new(&[(0, EditOutcome::Failed)]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let head = "a".repeat(60);
        tx.send(Ok(head.clone())).await.unwrap();
        tx.send(Ok("最後一句".into())).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        let whole = format!("{head}最後一句");
        assert_eq!(sender.screen(), vec![head, whole.clone()]);
        assert_eq!(result.segments, vec![whole]);
        assert_eq!(result.segment_message_ids, vec![101]);
        assert_eq!(result.final_message_id, Some(101));
    }

    /// The last version never reaching the screen is written down as a
    /// `kage::ui` anomaly with the message and how many characters were missing.
    #[tokio::test]
    async fn a_last_version_that_never_lands_is_recorded_as_a_screen_anomaly() {
        let (logs, _guard) = super::test_support::capture_logs();
        // Every edit refused; the anchor (send 0) lands, every later send refused.
        let refused_sends: Vec<usize> = (1..10).collect();
        let edits: Vec<(usize, EditOutcome)> = (0..10).map(|n| (n, EditOutcome::Failed)).collect();
        let sender = ScriptedSender::new(&edits).refusing_sends(&refused_sends);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok("最後一句".into())).await.unwrap();
        drop(tx);

        pump.pump(rx, "").await.unwrap();

        let logged = logs.take();
        assert!(logged.contains("kage::ui"), "{logged}");
        assert!(logged.contains("stream_tail_lost"), "{logged}");
        assert!(logged.contains("message_id=100"), "{logged}");
        assert!(logged.contains("missing_chars=4"), "{logged}");
    }

    /// A reply whose last segment ends right at a `[KAGE_SPLIT]` line leaves no
    /// text after it; a refused last segment is still a lost tail.
    #[tokio::test]
    async fn a_lost_last_segment_that_ends_at_a_split_marker_is_recorded() {
        let (logs, _guard) = super::test_support::capture_logs();
        let refused_sends: Vec<usize> = (1..10).collect();
        let edits: Vec<(usize, EditOutcome)> = (0..10).map(|n| (n, EditOutcome::Failed)).collect();
        let sender = ScriptedSender::new(&edits).refusing_sends(&refused_sends);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok("最後一句\n[KAGE_SPLIT]\n".to_string())).await.unwrap();
        drop(tx);

        pump.pump(rx, "").await.unwrap();

        let logged = logs.take();
        assert!(logged.contains("stream_tail_lost"), "{logged}");
        assert!(logged.contains("missing_chars=64"), "nothing of it reached the screen: {logged}");
    }

    /// When the fallback message lands the reader has the whole text: nothing
    /// to record.
    #[tokio::test]
    async fn a_last_version_that_lands_in_the_end_is_not_an_anomaly() {
        let (logs, _guard) = super::test_support::capture_logs();
        let sender = ScriptedSender::new(&[(0, EditOutcome::Failed)]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok("最後一句".into())).await.unwrap();
        drop(tx);

        pump.pump(rx, "").await.unwrap();

        assert!(!logs.take().contains("kage::ui"));
    }

    /// Call-site guard: the pump's end-of-reply path records the anomaly, and
    /// only after the retries (any slot still without an id, counting only the characters missing).
    #[test]
    fn the_pump_records_the_lost_tail_after_its_retries() {
        let src = include_str!("stream.rs");
        let code = src[..src.find(&["#[cfg(", "test)]"].concat()).unwrap()]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let record = ["ui_check::", "record("].concat();
        let at = code.find(&record).expect("the pump must record the anomaly");
        let retries = code.find("a segment never reached the screen").expect("retry loop");
        assert!(retries < at, "record after the final retry loop");
        let gate = code[..at].rfind("lost_chars > 0").expect("only when something is lost");
        assert!(at - gate < 200, "the record call sits under that gate");
        // Every segment counts, not just the last one.
        let sum = code[..at].rfind("slots.iter().filter(|slot| slot.id.is_none())").expect("sums every unsent slot");
        assert!(at - sum < 400, "the sum feeds the record call");
    }

    /// Telegram throttles the whole chat: a message posted right after a
    /// refused edit is refused as well, so the last 429 is waited out first.
    /// The edits and the new message share one budget of tries.
    #[tokio::test]
    async fn a_rate_limited_last_edit_waits_before_posting_anew() {
        let script: Vec<(usize, EditOutcome)> = (0..20).map(|n| (n, limited(40))).collect();
        let sender = ScriptedSender::new(&script);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let head = "a".repeat(60);
        tx.send(Ok(head.clone())).await.unwrap();
        tx.send(Ok("tail".into())).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        let edits = sender.edit_times();
        let sends = sender.send_times();
        assert_eq!(sends.len(), 2, "the anchor, then one complete message");
        assert_eq!(edits.len() + 1, MAX_EDIT_ATTEMPTS, "every try but the last is an edit");
        assert!(
            sends[1].duration_since(*edits.last().unwrap()) >= Duration::from_millis(40),
            "the new message must wait out the last 429, or it is refused too"
        );
        assert_eq!(sender.screen(), vec![head.clone(), format!("{head}tail")]);
        assert_eq!(result.segment_message_ids, vec![101]);
    }

    /// The wait Telegram asks for is waited out in full before the next try,
    /// however long it is; a try sent sooner is refused again. Runs on tokio's
    /// paused clock: the half hour passes without being waited.
    #[tokio::test(start_paused = true)]
    async fn a_long_retry_after_is_waited_out_in_full() {
        let asked = Duration::from_secs(600);
        let script: Vec<(usize, EditOutcome)> =
            (0..20).map(|n| (n, EditOutcome::RetryAfter(asked))).collect();
        let sender = ScriptedSender::new(&script);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok("tail".into())).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        let sends = sender.send_times();
        let tries: Vec<Instant> = sender.edit_times().into_iter().chain(sends.get(1).copied()).collect();
        assert_eq!(tries.len(), MAX_EDIT_ATTEMPTS, "three edits, then the new message");
        for (n, pair) in tries.windows(2).enumerate() {
            let waited = pair[1] - pair[0];
            assert!(
                waited >= asked && waited < asked + Duration::from_secs(1),
                "wait {n} was {waited:?}; Telegram asked for {asked:?}"
            );
        }
        assert_eq!(result.segment_message_ids, vec![101], "the new message shows all of it");
    }

    /// Neither the edit nor a new message landed: the segment is not claimed
    /// as on screen, and the reply keeps pointing at the message that is up.
    #[tokio::test]
    async fn a_message_that_could_not_be_finished_is_not_claimed() {
        // Closed by the final flush; the resend at the end is refused too.
        let sender = ScriptedSender::new(&[(0, EditOutcome::Failed)]).refusing_sends(&[1, 2]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok("最後一句".into())).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        assert!(result.segments.is_empty(), "{:?}", result.segments);
        assert!(result.segment_message_ids.is_empty());
        assert_eq!(result.final_message_id, Some(100), "the half-finished message is what is up");
        assert_eq!(result.unsent_segments, vec![0], "and the segment is reported unsent");

        // Closed by a split: send 1 is the new message for the first segment,
        // 2 the second segment, 3 the first one again at the end.
        let sender = ScriptedSender::new(&[(0, EditOutcome::Failed)]).refusing_sends(&[1, 3]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let second = "c".repeat(60);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok(format!("第一段結尾\n[KAGE_SPLIT]\n{second}"))).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        assert_eq!(result.segments, vec![second], "only the segment that reached the screen");
        assert_eq!(result.segment_message_ids, vec![101]);
        assert_eq!(result.unsent_segments, vec![0], "the first segment never got up");
    }

    /// The edit of a segment never landed and the complete text went up as a
    /// new message: the old message stays on screen with a shorter draft, and
    /// the reply has to say which one it is, or nothing can find it by id.
    #[tokio::test]
    async fn a_half_finished_message_left_on_screen_is_reported() {
        // Closed by the final flush: the edit fails for good, the new message lands.
        let sender = ScriptedSender::new(&[(0, EditOutcome::Failed)]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok("最後一句".into())).await.unwrap();
        drop(tx);
        let result = pump.pump(rx, "").await.unwrap();
        assert_eq!(result.segment_message_ids, vec![101]);
        assert_eq!(result.partial_message_ids, vec![100], "message 100 still shows the shorter draft");

        // Closed by a split in the middle of the reply.
        let sender = ScriptedSender::new(&[(0, EditOutcome::Failed)]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok(format!("第一段結尾\n[KAGE_SPLIT]\n{}", "c".repeat(60)))).await.unwrap();
        drop(tx);
        let result = pump.pump(rx, "").await.unwrap();
        assert_eq!(result.partial_message_ids, vec![100]);

        // Nothing new landed either: the half-finished one is all there is.
        let sender = ScriptedSender::new(&[(0, EditOutcome::Failed)]).refusing_sends(&[1, 2]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok("最後一句".into())).await.unwrap();
        drop(tx);
        let result = pump.pump(rx, "").await.unwrap();
        assert!(result.segment_message_ids.is_empty());
        assert_eq!(result.partial_message_ids, vec![100]);
    }

    /// The progress message of a Codex turn lost its last edit and went up
    /// again: the old one stays on screen, and the reply the answer's pump
    /// hands back has to name it too.
    #[tokio::test]
    async fn a_half_finished_progress_message_is_reported_with_the_answer() {
        // Edit 0 is the progress message's last edit; it fails for good.
        let sender = ScriptedSender::new(&[(0, EditOutcome::Failed)]);
        let pump = StreamPump::new(&sender);
        let (ctx, crx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let (atx, arx) = mpsc::channel::<Result<String, DispatchError>>(8);
        ctx.send(Ok("p".repeat(60))).await.unwrap();
        ctx.send(Ok("進度結尾".into())).await.unwrap();
        drop(ctx);
        atx.send(Ok("答案".into())).await.unwrap();
        drop(atx);
        let result = pump.pump_with_reasoning_and_commentary(None, Some(crx), arx, "", "").await.unwrap();
        assert_eq!(result.partial_message_ids, vec![100], "the progress message still shows the shorter draft");
    }

    /// The progress message was left half-finished, and then the answer never
    /// streamed (the completion carries it): the draft is still reported.
    #[tokio::test]
    async fn a_half_finished_progress_message_survives_an_answer_that_never_streamed() {
        let sender = ScriptedSender::new(&[(0, EditOutcome::Failed)]);
        let pump = StreamPump::new(&sender);
        let (ctx, crx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let (atx, arx) = mpsc::channel::<Result<String, DispatchError>>(8);
        ctx.send(Ok("p".repeat(60))).await.unwrap();
        ctx.send(Ok("進度結尾".into())).await.unwrap();
        drop(ctx);
        drop(atx);
        let result = pump.pump_with_reasoning_and_commentary(None, Some(crx), arx, "", "").await.unwrap();
        assert_eq!(result.partial_message_ids, vec![100]);
    }

    /// An edit that is only delayed by a 429 and then lands leaves no draft
    /// behind: nothing to report.
    #[tokio::test]
    async fn a_message_finished_in_place_is_not_reported_as_half_finished() {
        let sender = ScriptedSender::new(&[(0, EditOutcome::RetryAfter(Duration::from_millis(20)))]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok("最後一句".into())).await.unwrap();
        drop(tx);
        let result = pump.pump(rx, "").await.unwrap();
        assert_eq!(result.segment_message_ids, vec![100]);
        assert!(result.partial_message_ids.is_empty(), "{:?}", result.partial_message_ids);
    }

    /// A segment Telegram would not take is posted again
    /// before the reply ends, instead of the reply ending on half of it.
    #[tokio::test]
    async fn a_segment_that_never_landed_is_posted_again_before_the_reply_ends() {
        // The last edit fails, and so does the new message right after it.
        let sender = ScriptedSender::new(&[(0, EditOutcome::Failed)]).refusing_sends(&[1]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let head = "a".repeat(60);
        tx.send(Ok(head.clone())).await.unwrap();
        tx.send(Ok("最後一句".into())).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        let whole = format!("{head}最後一句");
        assert_eq!(sender.screen(), vec![head, whole.clone()], "the whole reply is on screen");
        assert_eq!(result.segments, vec![whole]);
        assert_eq!(result.segment_message_ids, vec![101]);
        assert_eq!(result.final_message_id, Some(101));
        assert!(result.unsent_segments.is_empty());
    }

    /// The middle one of three segments never got up while the reply was
    /// streaming. Posted again at the end it lands below the third, but keeps
    /// its own place in what the pump reports.
    #[tokio::test]
    async fn a_middle_segment_posted_again_keeps_its_place() {
        // Send 0 anchors the first segment, 1 is the second segment (refused),
        // 2 the third, 3 the second again at the end.
        let sender = ScriptedSender::new(&[]).refusing_sends(&[1]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let (a, b, c) = ("a".repeat(60), "b".repeat(60), "c".repeat(60));
        tx.send(Ok(a.clone())).await.unwrap();
        tx.send(Ok(format!("甲\n[KAGE_SPLIT]\n{b}"))).await.unwrap();
        tx.send(Ok(format!("乙\n[KAGE_SPLIT]\n{c}"))).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        let (first, second) = (format!("{a}甲"), format!("{b}乙"));
        assert_eq!(
            sender.screen(),
            vec![first.clone(), c.clone(), second.clone()],
            "the second segment is posted after the third"
        );
        assert_eq!(result.segments, vec![first, second, c]);
        assert_eq!(result.segment_message_ids, vec![100, 102, 101]);
        assert_eq!(result.final_message_id, Some(101), "the message showing the last segment");
        assert!(result.unsent_segments.is_empty());
    }

    /// The edit fails for good (the message is gone), then the new message
    /// gets a 429: it is waited out and sent again with the tries the edit
    /// did not use, so the segment is up in full before the next one starts —
    /// rather than taken for a refusal and left for the resend at the end.
    #[tokio::test]
    async fn a_new_message_refused_with_a_429_is_sent_again_after_the_wait() {
        // Two 429s: the new message needs all three tries the edit left it.
        let sender = ScriptedSender::new(&[(0, EditOutcome::Failed)])
            .limiting_sends(&[(1, Duration::from_millis(40)), (2, Duration::from_millis(40))]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let first = "a".repeat(60);
        let second = "c".repeat(60);
        tx.send(Ok(first.clone())).await.unwrap();
        tx.send(Ok(format!("第一段結尾\n[KAGE_SPLIT]\n{second}"))).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        let whole = format!("{first}第一段結尾");
        assert_eq!(
            sender.screen(),
            vec![first, whole.clone(), second.clone()],
            "the first segment is up in full before the second"
        );
        assert_eq!(sender.edit_times().len(), 1, "a failed edit is not tried again");
        let sends = sender.send_times();
        for n in [2, 3] {
            assert!(
                sends[n].duration_since(sends[n - 1]) >= Duration::from_millis(40),
                "send {n} must wait out the 429 before it"
            );
        }
        assert_eq!(result.segments, vec![whole, second]);
        assert_eq!(result.segment_message_ids, vec![101, 102]);
    }

    /// Nothing went up while the reply streamed; at the end the first segment
    /// is posted again but the second still is not. The reply must point at
    /// the message that is up — `None` would read as "nothing streamed", and
    /// the whole reply would be sent again on top of it.
    #[tokio::test]
    async fn a_reply_with_a_resent_segment_points_at_what_is_on_screen() {
        // 0: first anchor, 1: first close, 2: second at the final flush,
        // 3: first again at the end (lands), 4: second again (refused).
        let sender = ScriptedSender::new(&[]).refusing_sends(&[0, 1, 2, 4]);
        let pump = StreamPump::new(&sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let (a, b) = ("a".repeat(60), "b".repeat(60));
        tx.send(Ok(a.clone())).await.unwrap();
        tx.send(Ok(format!("甲\n[KAGE_SPLIT]\n{b}"))).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        let first = format!("{a}甲");
        assert_eq!(sender.screen(), vec![first.clone()]);
        assert_eq!(result.final_message_id, Some(100));
        assert_eq!(result.segments, vec![first]);
        assert_eq!(result.segment_message_ids, vec![100]);
        assert_eq!(result.unsent_segments, vec![1]);
    }

    /// A `[KAGE_SPLIT]` arriving while the chat cools down is not closed
    /// there and then — that would wait out the cooldown with the stream
    /// unread. It is closed once the wait is over, here at the end of the
    /// stream, and the segments still come out in order.
    #[tokio::test(start_paused = true)]
    async fn a_split_while_the_chat_cools_down_does_not_hold_up_the_stream() {
        let asked = Duration::from_secs(600);
        let sender = std::sync::Arc::new(ScriptedSender::new(&[(0, EditOutcome::RetryAfter(asked))]));
        let pump = StreamPump::new(&*sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(1);
        let watch = sender.clone();
        let producer = tokio::spawn(async move {
            tx.send(Ok("a".repeat(60))).await.unwrap();
            wait_until(|| watch.screen().len() == 1, "the anchor").await;
            tokio::time::sleep(MIN_INTERVAL + Duration::from_millis(100)).await;
            tx.send(Ok("b".repeat(60))).await.unwrap();
            wait_until(|| !watch.edit_times().is_empty(), "a mid-stream edit").await;
            tx.send(Ok(format!("甲\n[KAGE_SPLIT]\n{}", "c".repeat(60)))).await.unwrap();
            for _ in 0..5 {
                tx.send(Ok("d".repeat(60))).await.unwrap();
            }
            Instant::now()
        });

        let result = pump.pump(rx, "").await.unwrap();
        let fed = producer.await.unwrap();

        let edits = sender.edit_times();
        assert!(
            fed.duration_since(edits[0]) < Duration::from_secs(1),
            "the pump stopped reading for {:?} after the 429",
            fed.duration_since(edits[0])
        );
        assert_eq!(edits.len(), 2, "the refused edit, then the close");
        assert!(edits[1].duration_since(edits[0]) >= asked, "the close waits out the 429");
        let first = format!("{}{}甲", "a".repeat(60), "b".repeat(60));
        let second = format!("{}{}", "c".repeat(60), "d".repeat(300));
        assert_eq!(sender.screen(), vec![first.clone(), second.clone()]);
        assert_eq!(result.segments, vec![first, second]);
    }

    /// The chat is cooling down when the reply is cut short, and its message
    /// is showing the start of a control marker. That is the one thing worth
    /// the wait: the marker comes down once the chat takes calls again, and
    /// only then is the error handed on.
    #[tokio::test(start_paused = true)]
    async fn a_marker_on_screen_is_taken_down_after_the_wait_when_the_reply_is_cut_short() {
        let asked = Duration::from_secs(30);
        let sender = std::sync::Arc::new(ScriptedSender::new(&[(0, EditOutcome::RetryAfter(asked))]));
        let pump = StreamPump::new(&*sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(1);
        let watch = sender.clone();
        let start = "a".repeat(60);
        let first = format!("{start}\n[KAGE_REMEMBER: a private");
        let producer = tokio::spawn(async move {
            tx.send(Ok(first)).await.unwrap();
            wait_until(|| watch.screen().len() == 1, "the anchor").await;
            tokio::time::sleep(MIN_INTERVAL + Duration::from_millis(100)).await;
            tx.send(Ok(" note".repeat(12))).await.unwrap();
            wait_until(|| !watch.edit_times().is_empty(), "a mid-stream edit").await;
            tx.send(Err(DispatchError::Timeout("test".into()))).await.unwrap();
        });

        let result = pump.pump(rx, "").await;
        producer.await.unwrap();

        assert!(matches!(result, Err(DispatchError::Timeout(_))));
        let edits = sender.edit_times();
        assert_eq!(edits.len(), 2, "the refused edit, then the one that takes the marker down");
        assert!(edits[1].duration_since(edits[0]) >= asked, "it waits out the 429");
        assert_eq!(sender.screen(), vec![format!("{start}\n")]);
    }

    /// The edit that takes the start of a control marker down is itself
    /// answered with a 429. It is sent again after the wait, like any edit
    /// that nothing later would make up for — a bounded number of times.
    /// Text the throttle was holding is not worth that wait and gets one try.
    #[tokio::test(start_paused = true)]
    async fn a_marker_on_screen_is_taken_down_even_when_that_edit_is_rate_limited() {
        let asked = Duration::from_secs(30);
        let start = "a".repeat(60);
        let with_marker = format!("{start}\n[KAGE_REMEMBER: a private");
        let cut_short = |sender: std::sync::Arc<ScriptedSender>, chunks: Vec<String>| async move {
            let pump = StreamPump::new(&*sender);
            let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
            for chunk in chunks {
                tx.send(Ok(chunk)).await.unwrap();
            }
            tx.send(Err(DispatchError::Timeout("test".into()))).await.unwrap();
            drop(tx);
            let result = pump.pump(rx, "").await;
            assert!(matches!(result, Err(DispatchError::Timeout(_))), "the error is still the turn's outcome");
        };

        // Refused once: the marker comes down on the second try.
        let sender = std::sync::Arc::new(ScriptedSender::new(&[(0, EditOutcome::RetryAfter(asked))]));
        cut_short(sender.clone(), vec![with_marker.clone()]).await;
        let edits = sender.edit_times();
        assert_eq!(edits.len(), 2, "the refused edit, then the one that takes the marker down");
        assert!(edits[1].duration_since(edits[0]) >= asked, "it waits out the 429");
        assert_eq!(sender.screen(), vec![format!("{start}\n")]);

        // Refused every time: given up after the usual number of tries.
        let always: Vec<(usize, EditOutcome)> = (0..20).map(|n| (n, EditOutcome::RetryAfter(asked))).collect();
        let sender = std::sync::Arc::new(ScriptedSender::new(&always));
        cut_short(sender.clone(), vec![with_marker.clone()]).await;
        let edits = sender.edit_times();
        assert_eq!(edits.len(), MAX_EDIT_ATTEMPTS);
        assert!(edits.windows(2).all(|pair| pair[1].duration_since(pair[0]) >= asked), "each try waits out the one before");
        assert_eq!(sender.screen(), vec![with_marker.clone()]);

        // Refused for another reason: a wait would not change it.
        let sender = std::sync::Arc::new(ScriptedSender::new(&[(0, EditOutcome::Failed)]));
        cut_short(sender.clone(), vec![with_marker.clone()]).await;
        assert_eq!(sender.edit_times().len(), 1);

        // No marker on screen, only words the throttle was holding: one try,
        // so the notice of the failure does not wait behind them.
        let sender = std::sync::Arc::new(ScriptedSender::new(&[(0, EditOutcome::RetryAfter(asked))]));
        let before = Instant::now();
        cut_short(sender.clone(), vec![start.clone(), " and the last words".to_string()]).await;
        assert_eq!(sender.edit_times().len(), 1, "one try for the held words");
        assert!(before.elapsed() < asked, "nothing waited for");
        assert_eq!(sender.screen(), vec![start.clone()]);
    }

    /// The reply tag goes out before the agent starts. A 429 on it is not
    /// waited out there, but the reply that follows does not walk into it:
    /// its first message waits until the chat takes calls again.
    #[tokio::test(start_paused = true)]
    async fn a_429_on_the_reply_tag_is_waited_out_by_the_reply() {
        let asked = Duration::from_secs(600);
        let sender = ScriptedSender::new(&[]).limiting_sends(&[(0, asked)]);
        let pump = StreamPump::new(&sender);
        assert_eq!(pump.try_send_standalone("標籤").await, None);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        tx.send(Ok("a".repeat(60))).await.unwrap();
        tx.send(Ok("tail".into())).await.unwrap();
        drop(tx);

        let result = pump.pump(rx, "").await.unwrap();

        let sends = sender.send_times();
        assert_eq!(sends.len(), 2, "the refused tag, then the reply once");
        assert!(sends[1].duration_since(sends[0]) >= asked, "the reply waited out the tag's 429");
        assert_eq!(sender.screen(), vec![format!("{}tail", "a".repeat(60))]);
        assert_eq!(result.segment_message_ids, vec![100]);
    }

    /// A 429 in the middle of a reply is not slept on: the pump keeps reading
    /// the model's output, so the stream does not back up into the model's
    /// process. Only the last text the message gets waits for the cooldown.
    /// Paused clock: the ten minutes pass without being waited.
    #[tokio::test(start_paused = true)]
    async fn a_mid_stream_429_does_not_hold_up_the_stream() {
        let asked = Duration::from_secs(600);
        let sender = std::sync::Arc::new(ScriptedSender::new(&[(0, EditOutcome::RetryAfter(asked))]));
        let pump = StreamPump::new(&*sender);
        // Room for one chunk: a pump that stops reading blocks the producer.
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(1);
        let watch = sender.clone();
        let producer = tokio::spawn(async move {
            tx.send(Ok("a".repeat(60))).await.unwrap();
            wait_until(|| watch.screen().len() == 1, "the anchor").await;
            tokio::time::sleep(MIN_INTERVAL + Duration::from_millis(100)).await;
            tx.send(Ok("b".repeat(60))).await.unwrap();
            wait_until(|| !watch.edit_times().is_empty(), "a mid-stream edit").await;
            for _ in 0..5 {
                tx.send(Ok("c".repeat(60))).await.unwrap();
            }
            Instant::now()
        });

        let result = pump.pump(rx, "").await.unwrap();
        let fed = producer.await.unwrap();

        let edits = sender.edit_times();
        assert!(
            fed.duration_since(edits[0]) < Duration::from_secs(1),
            "the pump stopped reading for {:?} after the 429",
            fed.duration_since(edits[0])
        );
        assert_eq!(edits.len(), 2, "the refused edit, then the final flush");
        assert!(
            edits[1].duration_since(edits[0]) >= asked,
            "the final flush must wait out the 429, or it is refused too"
        );
        let whole = format!("{}{}{}", "a".repeat(60), "b".repeat(60), "c".repeat(300));
        assert_eq!(sender.screen(), vec![whole.clone()]);
        assert_eq!(result.segments, vec![whole]);
    }

    /// Progress and answer are two streams, shown one after the other. The
    /// progress message's last text waits out a 429 — and while it does, the
    /// answer must still be read: the Codex reader feeding it serves every
    /// turn, and a send into a full channel stops all of them.
    /// Paused clock: the ten minutes pass without being waited.
    #[tokio::test(start_paused = true)]
    async fn the_answer_is_read_while_the_progress_message_waits_out_a_429() {
        let asked = Duration::from_secs(600);
        let sender = ScriptedSender::new(&[]).limiting_sends(&[(0, asked)]);
        let pump = StreamPump::new(&sender);
        let (progress_tx, progress_rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        // Room for one chunk: a pump that stops reading blocks the producer.
        let (answer_tx, answer_rx) = mpsc::channel::<Result<String, DispatchError>>(1);
        let started = Instant::now();
        let producer = tokio::spawn(async move {
            progress_tx.send(Ok("查資料中".into())).await.unwrap();
            drop(progress_tx);
            for _ in 0..5 {
                answer_tx.send(Ok("答".repeat(30))).await.unwrap();
            }
            Instant::now()
        });

        let result = pump
            .pump_with_reasoning_and_commentary(None, Some(progress_rx), answer_rx, "", "")
            .await
            .unwrap();
        let fed = producer.await.unwrap();

        assert!(
            fed.duration_since(started) < Duration::from_secs(1),
            "the answer was not read for {:?} while the progress message waited",
            fed.duration_since(started)
        );
        let sends = sender.send_times();
        assert!(sends[1].duration_since(sends[0]) >= asked, "the progress message waited out its 429");
        assert_eq!(sender.screen(), vec!["查資料中".to_string(), "答".repeat(150)]);
        assert_eq!(result.segments, vec!["答".repeat(150)]);
    }

    /// The same with thinking shown first: the answer is read while the
    /// thinking message waits out a 429.
    #[tokio::test(start_paused = true)]
    async fn the_answer_is_read_while_the_thinking_message_waits_out_a_429() {
        let asked = Duration::from_secs(600);
        let sender = ScriptedSender::new(&[]).limiting_sends(&[(0, asked)]);
        let pump = StreamPump::new(&sender);
        let (thinking_tx, thinking_rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let (answer_tx, answer_rx) = mpsc::channel::<Result<String, DispatchError>>(1);
        let started = Instant::now();
        let producer = tokio::spawn(async move {
            thinking_tx.send(Ok("想一下".into())).await.unwrap();
            drop(thinking_tx);
            for _ in 0..5 {
                answer_tx.send(Ok("答".repeat(30))).await.unwrap();
            }
            Instant::now()
        });

        let result = pump.pump_with_reasoning(Some(thinking_rx), answer_rx, "", "").await.unwrap();
        let fed = producer.await.unwrap();

        assert!(
            fed.duration_since(started) < Duration::from_secs(1),
            "the answer was not read for {:?} while the thinking message waited",
            fed.duration_since(started)
        );
        assert_eq!(sender.screen(), vec!["想一下".to_string(), "答".repeat(150)]);
        assert_eq!(result.segments, vec!["答".repeat(150)]);
    }

    /// All three shown: while the thinking message waits out a 429, progress
    /// and answer are both read.
    #[tokio::test(start_paused = true)]
    async fn progress_and_answer_are_read_while_the_thinking_message_waits_out_a_429() {
        let asked = Duration::from_secs(600);
        let sender = ScriptedSender::new(&[]).limiting_sends(&[(0, asked)]);
        let pump = StreamPump::new(&sender);
        let (thinking_tx, thinking_rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let (progress_tx, progress_rx) = mpsc::channel::<Result<String, DispatchError>>(1);
        let (answer_tx, answer_rx) = mpsc::channel::<Result<String, DispatchError>>(1);
        let started = Instant::now();
        let producer = tokio::spawn(async move {
            thinking_tx.send(Ok("想一下".into())).await.unwrap();
            drop(thinking_tx);
            for _ in 0..5 {
                progress_tx.send(Ok("查".repeat(30))).await.unwrap();
            }
            drop(progress_tx);
            for _ in 0..5 {
                answer_tx.send(Ok("答".repeat(30))).await.unwrap();
            }
            Instant::now()
        });

        let result = pump
            .pump_with_reasoning_and_commentary(Some(thinking_rx), Some(progress_rx), answer_rx, "", "")
            .await
            .unwrap();
        let fed = producer.await.unwrap();

        assert!(
            fed.duration_since(started) < Duration::from_secs(1),
            "progress and answer were not read for {:?} while the thinking message waited",
            fed.duration_since(started)
        );
        assert_eq!(
            sender.screen(),
            vec!["想一下".to_string(), "查".repeat(150), "答".repeat(150)]
        );
        assert_eq!(result.segments, vec!["答".repeat(150)]);
    }

    /// A `[KAGE_SPLIT]` whose close is the first call Telegram refuses: no
    /// cooldown was known when the close started, and a close that waited
    /// out the 429 there stopped the pump reading for the whole wait. The
    /// close is tried again once the stream ends, after the wait.
    /// Paused clock: the ten minutes pass without being waited.
    #[tokio::test(start_paused = true)]
    async fn a_split_closed_into_its_first_429_does_not_hold_up_the_stream() {
        let asked = Duration::from_secs(600);
        let sender = std::sync::Arc::new(ScriptedSender::new(&[(0, EditOutcome::RetryAfter(asked))]));
        let pump = StreamPump::new(&*sender);
        // Room for one chunk: a pump that stops reading blocks the producer.
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(1);
        let watch = sender.clone();
        let producer = tokio::spawn(async move {
            tx.send(Ok("a".repeat(60))).await.unwrap();
            wait_until(|| watch.screen().len() == 1, "the anchor").await;
            tx.send(Ok(format!("甲\n[KAGE_SPLIT]\n{}", "c".repeat(60)))).await.unwrap();
            wait_until(|| !watch.edit_times().is_empty(), "the close").await;
            for _ in 0..5 {
                tx.send(Ok("d".repeat(60))).await.unwrap();
            }
            Instant::now()
        });

        let result = pump.pump(rx, "").await.unwrap();
        let fed = producer.await.unwrap();

        let edits = sender.edit_times();
        assert!(
            fed.duration_since(edits[0]) < Duration::from_secs(1),
            "the pump stopped reading for {:?} after the 429",
            fed.duration_since(edits[0])
        );
        assert_eq!(edits.len(), 2, "the refused close, then the close after the wait");
        assert!(edits[1].duration_since(edits[0]) >= asked, "the close waits out the 429");
        let first = format!("{}甲", "a".repeat(60));
        let second = format!("{}{}", "c".repeat(60), "d".repeat(300));
        assert_eq!(sender.screen(), vec![first.clone(), second.clone()]);
        assert_eq!(result.segments, vec![first, second]);
    }

    /// The same for a segment with no message yet: it is closed by posting
    /// it, and a 429 on that post is not slept on in the middle of the reply.
    #[tokio::test(start_paused = true)]
    async fn a_split_posted_into_its_first_429_does_not_hold_up_the_stream() {
        let asked = Duration::from_secs(600);
        let sender = std::sync::Arc::new(ScriptedSender::new(&[]).limiting_sends(&[(0, asked)]));
        let pump = StreamPump::new(&*sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(1);
        let watch = sender.clone();
        let producer = tokio::spawn(async move {
            // Too short to have been posted before its marker arrives.
            tx.send(Ok(format!("短\n[KAGE_SPLIT]\n{}", "c".repeat(60)))).await.unwrap();
            wait_until(|| !watch.send_times().is_empty(), "the close").await;
            for _ in 0..5 {
                tx.send(Ok("d".repeat(60))).await.unwrap();
            }
            Instant::now()
        });

        let result = pump.pump(rx, "").await.unwrap();
        let fed = producer.await.unwrap();

        let sends = sender.send_times();
        assert!(
            fed.duration_since(sends[0]) < Duration::from_secs(1),
            "the pump stopped reading for {:?} after the 429",
            fed.duration_since(sends[0])
        );
        assert_eq!(sends.len(), 3, "the refused close, the close after the wait, the second segment");
        assert!(sends[1].duration_since(sends[0]) >= asked, "the close waits out the 429");
        let second = format!("{}{}", "c".repeat(60), "d".repeat(300));
        assert_eq!(sender.screen(), vec!["短".to_string(), second.clone()]);
        assert_eq!(result.segments, vec!["短".to_string(), second]);
    }

    /// A close Telegram asked to wait for leaves its segment unclosed. No
    /// update may show that segment and the start of the next one in the
    /// same message — not even when the wait is already over (`0` here) and
    /// the update is due.
    #[tokio::test(start_paused = true)]
    async fn a_segment_left_unclosed_is_never_shown_with_the_next_one() {
        let sender = std::sync::Arc::new(ScriptedSender::new(&[(0, EditOutcome::RetryAfter(Duration::ZERO))]));
        let pump = StreamPump::new(&*sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(1);
        let watch = sender.clone();
        let producer = tokio::spawn(async move {
            tx.send(Ok("a".repeat(60))).await.unwrap();
            wait_until(|| watch.screen().len() == 1, "the anchor").await;
            // Past the throttle: this chunk would go out as an update.
            tokio::time::sleep(MIN_INTERVAL + Duration::from_millis(100)).await;
            tx.send(Ok(format!("甲\n[KAGE_SPLIT]\n{}", "c".repeat(60)))).await.unwrap();
            wait_until(|| !watch.edit_times().is_empty(), "the close").await;
            tx.send(Ok("d".repeat(60))).await.unwrap();
        });

        let result = pump.pump(rx, "").await.unwrap();
        producer.await.unwrap();

        let edits = sender.edits.lock().unwrap().clone();
        assert!(
            edits.iter().all(|(_, mid, text)| *mid != 100 || !text.contains('c')),
            "the first message was edited with the next segment in it: {edits:?}"
        );
        let first = format!("{}甲", "a".repeat(60));
        let second = format!("{}{}", "c".repeat(60), "d".repeat(60));
        assert_eq!(sender.screen(), vec![first.clone(), second.clone()]);
        assert_eq!(result.segments, vec![first, second]);
    }

    /// The one-shot quota notice goes out once the turn is over. When the
    /// tag correction before it ended on a 429, a notice sent at once is
    /// refused and gone — it was taken, nothing sends it again. It waits.
    #[tokio::test(start_paused = true)]
    async fn a_notice_waits_out_the_cooldown_it_inherits() {
        let asked = Duration::from_secs(600);
        let refused: Vec<(usize, EditOutcome)> =
            (0..MAX_EDIT_ATTEMPTS).map(|n| (n, EditOutcome::RetryAfter(asked))).collect();
        let sender = ScriptedSender::new(&refused);
        let pump = StreamPump::new(&sender);
        let tag = pump.try_send_standalone("舊標籤").await.unwrap();
        pump.edit_standalone(tag, "新標籤").await;

        let sent = pump.send_standalone("⚠️ 提醒").await;

        let edits = sender.edit_times();
        let sends = sender.send_times();
        assert_eq!(edits.len(), MAX_EDIT_ATTEMPTS);
        assert_eq!(sends.len(), 2, "the tag, then the notice once");
        assert!(
            sends[1].duration_since(*edits.last().unwrap()) >= asked,
            "the notice must wait out the 429 the correction ended on, or it is refused"
        );
        assert_eq!(sent, Some(101));
        assert_eq!(sender.screen(), vec!["舊標籤".to_string(), "⚠️ 提醒".to_string()]);
    }

    /// A 429 on the notice itself is waited out and the notice sent again.
    #[tokio::test(start_paused = true)]
    async fn a_429_on_a_notice_is_waited_out_and_it_is_sent_again() {
        let asked = Duration::from_secs(30);
        let sender = ScriptedSender::new(&[]).limiting_sends(&[(0, asked)]);
        let pump = StreamPump::new(&sender);

        let sent = pump.send_standalone("⚠️ 提醒").await;

        let sends = sender.send_times();
        assert_eq!(sends.len(), 2, "the refused notice, then the notice again");
        assert!(sends[1].duration_since(sends[0]) >= asked);
        assert_eq!(sent, Some(100));
        assert_eq!(sender.screen(), vec!["⚠️ 提醒".to_string()]);
    }

    /// The reply tag is sent before the agent starts, so it never waits; and
    /// while the chat is known to cool down it is not tried at all — it would
    /// only be refused.
    #[tokio::test(start_paused = true)]
    async fn the_reply_tag_is_not_tried_while_the_chat_cools_down() {
        let asked = Duration::from_secs(600);
        let sender = ScriptedSender::new(&[]).limiting_sends(&[(0, asked)]);
        let pump = StreamPump::new(&sender);
        assert_eq!(pump.try_send_standalone("標籤").await, None);
        let started = Instant::now();

        assert_eq!(pump.try_send_standalone("標籤").await, None);

        assert_eq!(sender.send_times().len(), 1, "no second try inside the cooldown");
        assert!(Instant::now().duration_since(started) < Duration::from_secs(1), "and no wait");
    }

    /// While the chat cools down, no update is tried: each would be refused
    /// and Telegram only lengthens the wait for a chat that keeps calling.
    #[tokio::test(start_paused = true)]
    async fn no_update_is_tried_while_the_chat_cools_down() {
        let asked = Duration::from_secs(60);
        let sender = std::sync::Arc::new(ScriptedSender::new(&[(0, EditOutcome::RetryAfter(asked))]));
        let pump = StreamPump::new(&*sender);
        let (tx, rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        let watch = sender.clone();
        let producer = tokio::spawn(async move {
            tx.send(Ok("a".repeat(60))).await.unwrap();
            wait_until(|| watch.screen().len() == 1, "the anchor").await;
            tokio::time::sleep(MIN_INTERVAL + Duration::from_millis(100)).await;
            tx.send(Ok("b".repeat(60))).await.unwrap();
            wait_until(|| !watch.edit_times().is_empty(), "a mid-stream edit").await;
            // Past the throttle twice more, still inside the cooldown.
            for text in ["c", "d"] {
                tokio::time::sleep(MIN_INTERVAL + Duration::from_millis(100)).await;
                tx.send(Ok(text.repeat(60))).await.unwrap();
            }
        });

        pump.pump(rx, "").await.unwrap();
        producer.await.unwrap();

        let edits = sender.edit_times();
        assert_eq!(edits.len(), 2, "the refused edit, then only the final flush");
        assert!(edits[1].duration_since(edits[0]) >= asked);
        let whole = ["a", "b", "c", "d"].map(|t| t.repeat(60)).concat();
        assert_eq!(sender.screen(), vec![whole]);
    }

    /// The reply-tag correction goes through the same resend.
    #[tokio::test]
    async fn a_standalone_edit_is_resent_after_a_429() {
        let (logs, _guard) = super::test_support::capture_logs();
        let sender = ScriptedSender::new(&[(0, limited(10))]);
        let pump = StreamPump::new(&sender);
        let mid = pump.send_standalone("舊標籤").await.unwrap();

        pump.edit_standalone(mid, "新標籤").await;

        assert_eq!(sender.screen(), vec!["新標籤".to_string()]);
        let logged = logs.take();
        assert!(!logged.contains("ERROR"), "the edit landed, nothing to report: {logged}");
    }

    /// A correction that never lands leaves the old text, and says so in the
    /// log — the only place that tells the two apart afterwards.
    #[tokio::test]
    async fn a_standalone_edit_that_never_lands_is_logged() {
        let (logs, _guard) = super::test_support::capture_logs();
        let refused: Vec<(usize, EditOutcome)> =
            (0..MAX_EDIT_ATTEMPTS).map(|n| (n, EditOutcome::Failed)).collect();
        let sender = ScriptedSender::new(&refused);
        let pump = StreamPump::new(&sender);
        let mid = pump.send_standalone("舊標籤").await.unwrap();

        pump.edit_standalone(mid, "新標籤").await;

        assert_eq!(sender.screen(), vec!["舊標籤".to_string()]);
        let logged = logs.take();
        assert!(logged.contains("ERROR"), "a correction that never landed is logged: {logged:?}");
    }
}
