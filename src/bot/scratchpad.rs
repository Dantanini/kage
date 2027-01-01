
use teloxide::prelude::*;
use teloxide::types::{ChatId, MessageId};
use tracing::warn;

use crate::bot::state::JobState;

pub async fn upsert(
    bot: &crate::bot::outbound::Tg,
    chat_id: i64,
    thread_id: Option<i32>,
    reply_to_msg_id: Option<i32>,
    text: &str,
    job: &mut JobState,
) -> bool {
    if let Some(msg_id) = job.scratchpad_msg_id() {
        // Edit existing.
        return match bot
            .edit(ChatId(chat_id), MessageId(msg_id), text)
            .await
        {
            Ok(_) => true,
            Err(e) => {
                // "message is not modified" is a benign 400 we'd hit when
                // edit text == current text — the text is on screen.
                let estr = e.to_string();
                if estr.contains("message is not modified") {
                    true
                } else {
                    warn!(
                        target: "kage::bot::scratchpad",
                        error = %e,
                        msg_id,
                        "scratchpad edit failed (ignored)"
                    );
                    false
                }
            }
        };
    }
    let mut req = bot.send(ChatId(chat_id), text);
    if let Some(tid) = thread_id {
        req = req.message_thread_id(tid);
    }
    if let Some(rid) = reply_to_msg_id {
        // Posted without the quote when that message is gone.
        req = req.reply_to_message_id(MessageId(rid)).allow_sending_without_reply(true);
    }
    match req.await {
        Ok(msg) => {
            job.set_scratchpad_msg_id(msg.id.0);
            true
        }
        Err(e) => {
            warn!(
                target: "kage::bot::scratchpad",
                error = %e,
                "scratchpad send failed (ignored)"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    /// The status card quotes the message the turn answers. When that message
    /// is gone the card is still posted, without the quote.
    #[test]
    fn the_status_card_is_still_posted_when_the_quoted_message_is_gone() {
        let src = include_str!("scratchpad.rs");
        let body = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len())];
        let flat: String = body.split_whitespace().collect();
        assert!(
            flat.contains(&["req=req.reply_to_message_id(MessageId(rid))", ".allow_sending_without_reply(true);"].concat()),
            "the quote is optional"
        );
    }
}
