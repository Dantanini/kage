
use teloxide::types::{ChatId, MessageId};
use tracing::warn;

/// What the first draft message is turned into.
pub const POINTER: &str = "（完整回答在下面）";

/// The two Telegram operations retirement needs; injectable for tests.
#[async_trait::async_trait]
pub trait DraftOps: Send + Sync {
    async fn edit(&self, id: i32, text: &str) -> Result<(), String>;
    async fn delete(&self, id: i32) -> Result<(), String>;
}

pub struct Telegram<'a> {
    pub bot: &'a super::outbound::Tg,
    pub chat_id: i64,
}

#[async_trait::async_trait]
impl DraftOps for Telegram<'_> {
    async fn edit(&self, id: i32, text: &str) -> Result<(), String> {
        self.bot
            .edit(ChatId(self.chat_id), MessageId(id), text)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    async fn delete(&self, id: i32) -> Result<(), String> {
        self.bot
            .delete(ChatId(self.chat_id), MessageId(id))
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// Edit the first draft message to [`POINTER`], delete the rest. Call ONLY
/// after the replacement was delivered. Never fails: every error is a warn.
pub async fn retire(ops: &dyn DraftOps, ids: &[i32]) {
    let Some((first, rest)) = ids.split_first() else {
        return;
    };
    if let Err(error) = ops.edit(*first, POINTER).await {
        warn!(target: "kage::bot::superseded_draft", %error, id = first, "could not fold superseded draft; left as-is");
    }
    for id in rest {
        if let Err(error) = ops.delete(*id).await {
            warn!(target: "kage::bot::superseded_draft", %error, id, "could not delete superseded draft segment; left as-is");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        log: Mutex<Vec<String>>,
        fail_edit: bool,
        fail_delete: Option<i32>,
    }

    #[async_trait::async_trait]
    impl DraftOps for Fake {
        async fn edit(&self, id: i32, text: &str) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("edit {id} {text}"));
            if self.fail_edit { Err("400".into()) } else { Ok(()) }
        }
        async fn delete(&self, id: i32) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("delete {id}"));
            if self.fail_delete == Some(id) { Err("400".into()) } else { Ok(()) }
        }
    }

    #[tokio::test]
    async fn first_draft_becomes_pointer_and_the_rest_are_deleted() {
        let fake = Fake::default();
        retire(&fake, &[11, 12, 13]).await;
        assert_eq!(
            *fake.log.lock().unwrap(),
            vec![format!("edit 11 {POINTER}"), "delete 12".into(), "delete 13".into()]
        );
    }

    #[tokio::test]
    async fn single_draft_is_only_edited() {
        let fake = Fake::default();
        retire(&fake, &[7]).await;
        assert_eq!(*fake.log.lock().unwrap(), vec![format!("edit 7 {POINTER}")]);
    }

    #[tokio::test]
    async fn no_draft_touches_nothing() {
        let fake = Fake::default();
        retire(&fake, &[]).await;
        assert!(fake.log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn failures_only_warn_and_the_rest_still_run() {
        let fake = Fake { fail_edit: true, fail_delete: Some(12), ..Default::default() };
        retire(&fake, &[11, 12, 13]).await;
        assert_eq!(
            *fake.log.lock().unwrap(),
            vec![format!("edit 11 {POINTER}"), "delete 12".into(), "delete 13".into()]
        );
    }

    #[test]
    fn pointer_is_one_line() {
        assert!(!POINTER.contains('\n'));
    }
}
