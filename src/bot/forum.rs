//! Telegram forum supergroup API wrappers.
//!
//! Friendly façade over teloxide's forum methods so the rest of kage can
//! create / close / edit / delete forum threads without touching teloxide
//! request types directly.
//!
//! All operations target a single supergroup `chat_id` (the kage data dir's
//! configured supergroup). Operations are async and return either the new
//! thread id (for create) or `()` (for close/edit/delete) on success.
//!
//! These wrappers do NOT mutate `config.yaml` or write to disk — they only
//! talk to TG. The caller is responsible for syncing the resulting thread_id
//! into config or the topics registry.

use teloxide::prelude::*;
use teloxide::types::ChatId;

/// Errors from forum operations.
#[derive(Debug, thiserror::Error)]
pub enum ForumError {
    /// Underlying teloxide / Bot API error.
    #[error("telegram API error: {0}")]
    Telegram(#[from] teloxide::RequestError),
}

/// Create a new forum topic (thread) in `chat_id`. Returns the new
/// `message_thread_id` you should write into config / topics registry.
pub async fn create_topic(
    bot: &crate::bot::outbound::Tg,
    chat_id: i64,
    name: impl Into<String>,
) -> Result<i32, ForumError> {
    let topic = bot
        .create_forum_topic(ChatId(chat_id), name)
        .await?;
    Ok(topic.message_thread_id)
}

/// Edit a forum topic's name.
///
/// Telegram returns `Bad Request: TOPIC_NOT_MODIFIED` when the new
/// name is byte-identical to the current TG topic name — that's not
/// a failure for our purposes (the desired end-state is "topic is
/// named `new_name`" and that already holds). Treat it as `Ok(())`
/// so the caller's step 2+3 (mv dir + config edit) can still run
/// when the operator renamed the topic manually on TG before
/// running `/rename`.
pub async fn rename_topic(
    bot: &crate::bot::outbound::Tg,
    chat_id: i64,
    thread_id: i32,
    new_name: impl Into<String>,
) -> Result<(), ForumError> {
    match bot
        .edit_forum_topic(ChatId(chat_id), thread_id)
        .name(new_name.into())
        .await
    {
        Ok(_) => Ok(()),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("TOPIC_NOT_MODIFIED") {
                tracing::info!(
                    target: "kage::bot::forum",
                    thread_id,
                    "editForumTopic: TG name already matches — treating as no-op"
                );
                Ok(())
            } else {
                Err(e.into())
            }
        }
    }
}

/// Close a forum topic (visible but no new messages). Used by archive flow.
pub async fn close_topic(
    bot: &crate::bot::outbound::Tg,
    chat_id: i64,
    thread_id: i32,
) -> Result<(), ForumError> {
    bot.close_forum_topic(ChatId(chat_id), thread_id).await?;
    Ok(())
}

/// Reopen a previously closed forum topic.
pub async fn reopen_topic(
    bot: &crate::bot::outbound::Tg,
    chat_id: i64,
    thread_id: i32,
) -> Result<(), ForumError> {
    bot.reopen_forum_topic(ChatId(chat_id), thread_id).await?;
    Ok(())
}

/// Permanently delete a forum topic and all its messages.
pub async fn delete_topic(
    bot: &crate::bot::outbound::Tg,
    chat_id: i64,
    thread_id: i32,
) -> Result<(), ForumError> {
    bot.delete_forum_topic(ChatId(chat_id), thread_id).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    // Live API not exercised in unit tests — would need a real bot token + a
    // forum supergroup. Smoke coverage lives in R18.7 once the daemon is
    // running end-to-end against the real fixture data dir.
    //
    // What we CAN test here: the wrapper signatures compile, errors map
    // cleanly. Compile-time check is sufficient for now.
    use super::*;

    #[test]
    fn forum_error_implements_std_error() {
        // Sanity that ForumError is a proper std::error::Error (anyhow-friendly).
        fn assert_error<E: std::error::Error>() {}
        assert_error::<ForumError>();
    }
}
