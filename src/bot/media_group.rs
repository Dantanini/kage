
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use teloxide::types::Message;
use tokio::sync::Mutex;

/// How long to wait after the first message of a new media group before
/// flushing the buffer. Tuned for TG album delivery (~500ms typical)
/// plus a generous margin for a follow-up text-only message.
pub const FLUSH_DELAY: Duration = Duration::from_millis(1500);

/// Outcome of pushing a message into the buffer. The caller acts on
/// this — kage only spawns a flush timer when the message creates a
/// fresh group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    /// First message in a brand-new group. Caller MUST spawn the flush
    /// timer task; otherwise the buffer leaks.
    StartedGroup,
    /// Group already existed; this message was appended. Timer is
    /// already running from the earlier first message — no action
    /// required.
    AppendedToGroup,
}

/// Per-process buffer keyed by `media_group_id`. Cheap to clone
/// (Arc-shared).
#[derive(Clone, Default)]
pub struct MediaGroupBuffer {
    inner: Arc<Mutex<HashMap<String, Vec<Message>>>>,
}

impl MediaGroupBuffer {
    /// Build an empty buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Append `msg` to the buffer for `group_id`. Returns whether this
    /// call created a new group (and therefore the caller is
    /// responsible for spawning the flush timer).
    pub async fn push(&self, group_id: &str, msg: Message) -> PushOutcome {
        let mut guard = self.inner.lock().await;
        match guard.get_mut(group_id) {
            Some(v) => {
                v.push(msg);
                PushOutcome::AppendedToGroup
            }
            None => {
                guard.insert(group_id.to_string(), vec![msg]);
                PushOutcome::StartedGroup
            }
        }
    }

    /// Drain the buffer for `group_id`. Returns the messages in arrival
    /// order so callers can keep the first one as the "lead" (its msg_id
    /// is what the user sees the agent reply against).
    pub async fn take(&self, group_id: &str) -> Vec<Message> {
        self.inner
            .lock()
            .await
            .remove(group_id)
            .unwrap_or_default()
    }

    /// Read-only snapshot of how many groups are currently buffered.
    /// Used by tests + optional health log; runtime code only relies on
    /// `push` / `take`.
    pub async fn len(&self) -> usize {
        self.inner.lock().await.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use teloxide::types::{
        Chat, ChatId, ChatKind, ChatPrivate, MediaKind, MediaText, Message, MessageCommon,
        MessageId, MessageKind,
    };

    fn dummy_text_msg(id: i32) -> Message {
        // teloxide::Message is large; we only touch a couple fields in
        // tests. Build via struct literal so we don't depend on a
        // builder API that may move between crate versions.
        Message {
            id: MessageId(id),
            thread_id: None,
            date: chrono::Utc::now(),
            chat: Chat {
                id: ChatId(1),
                kind: ChatKind::Private(ChatPrivate {
                    username: None,
                    first_name: None,
                    last_name: None,
                    bio: None,
                    has_private_forwards: None,
                    has_restricted_voice_and_video_messages: None,
                    emoji_status_custom_emoji_id: None,
                }),
                photo: None,
                pinned_message: None,
                message_auto_delete_time: None,
                has_hidden_members: false,
                has_aggressive_anti_spam_enabled: false,
            },
            via_bot: None,
            kind: MessageKind::Common(MessageCommon {
                from: None,
                sender_chat: None,
                author_signature: None,
                forward: None,
                reply_to_message: None,
                edit_date: None,
                media_kind: MediaKind::Text(MediaText {
                    text: format!("msg {id}"),
                    entities: vec![],
                }),
                reply_markup: None,
                is_topic_message: false,
                is_automatic_forward: false,
                has_protected_content: false,
            }),
        }
    }

    #[tokio::test]
    async fn first_push_starts_group() {
        let buf = MediaGroupBuffer::new();
        let outcome = buf.push("g1", dummy_text_msg(1)).await;
        assert_eq!(outcome, PushOutcome::StartedGroup);
        assert_eq!(buf.len().await, 1);
    }

    #[tokio::test]
    async fn subsequent_push_appends() {
        let buf = MediaGroupBuffer::new();
        buf.push("g1", dummy_text_msg(1)).await;
        let outcome = buf.push("g1", dummy_text_msg(2)).await;
        assert_eq!(outcome, PushOutcome::AppendedToGroup);
        assert_eq!(buf.len().await, 1);
    }

    #[tokio::test]
    async fn take_drains_and_preserves_order() {
        let buf = MediaGroupBuffer::new();
        buf.push("g1", dummy_text_msg(1)).await;
        buf.push("g1", dummy_text_msg(2)).await;
        buf.push("g1", dummy_text_msg(3)).await;
        let drained = buf.take("g1").await;
        assert_eq!(drained.len(), 3);
        assert_eq!(drained[0].id.0, 1);
        assert_eq!(drained[1].id.0, 2);
        assert_eq!(drained[2].id.0, 3);
        assert_eq!(buf.len().await, 0);
    }

    #[tokio::test]
    async fn take_unknown_group_returns_empty() {
        let buf = MediaGroupBuffer::new();
        let drained = buf.take("never-existed").await;
        assert!(drained.is_empty());
    }

    #[tokio::test]
    async fn different_groups_dont_mix() {
        let buf = MediaGroupBuffer::new();
        buf.push("g1", dummy_text_msg(1)).await;
        buf.push("g2", dummy_text_msg(2)).await;
        buf.push("g1", dummy_text_msg(3)).await;
        let g1 = buf.take("g1").await;
        let g2 = buf.take("g2").await;
        assert_eq!(g1.len(), 2);
        assert_eq!(g2.len(), 1);
    }
}
