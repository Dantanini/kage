//! Restart-safe result recovery and Telegram delivery for cross-agent asks.
use super::relay_tasks::{Stage, Store, Task};
use super::teloxide_runner::BotServices;
use teloxide::{prelude::*, RequestError};
use super::outbound::DocumentOutcome;

/// Transport is injectable: tests exercise the same send/checkpoint loop as TG.
#[async_trait::async_trait]
pub trait Transport: Send + Sync {
    async fn text(&self, task: &Task, index: usize) -> Result<i32, String>;
    async fn file(&self, task: &Task, index: usize) -> Result<Option<i32>, RequestError>;
    async fn unknown_file_notice(&self, task: &Task, index: usize);
}

pub struct Telegram<'a>(pub &'a super::outbound::Tg);
#[async_trait::async_trait]
impl Transport for Telegram<'_> {
    async fn text(&self, task: &Task, index: usize) -> Result<i32, String> {
        super::tg_quota::global().acquire(task.origin.chat_id).await;
        let mut req = self
            .0
            .send(ChatId(task.origin.chat_id), task.chunks[index].clone());
        if let Some(tid) = task.origin.thread_id {
            req = req.message_thread_id(tid);
        }
        // Quote the source for attribution, but allow delivery when it was
        // deleted during the consultation or restart. No permanent 400 loop.
        if index == 0 {
            req = req
                .reply_to_message_id(teloxide::types::MessageId(task.origin.message_id))
                .allow_sending_without_reply(true);
        }
        req.await.map(|m| m.id.0).map_err(|e| e.to_string())
    }
    async fn file(&self, task: &Task, index: usize) -> Result<Option<i32>, RequestError> {
        super::tg_quota::global().acquire(task.origin.chat_id).await;
        match self.0.send_document(ChatId(task.origin.chat_id), &task.attachments[index], None, task.origin.thread_id, None).await {
            DocumentOutcome::Delivered(message) => Ok(Some(message.id.0)),
            DocumentOutcome::NotDelivered(e) => Err(e),
            DocumentOutcome::Unknown => Ok(None),
        }
    }

    async fn unknown_file_notice(&self, task: &Task, index: usize) {
        self.0.unknown_document_notice(ChatId(task.origin.chat_id), task.origin.thread_id, &task.attachments[index]).await;
    }
}

/// Caller owns the per-task lock across every send and every checkpoint.
pub async fn deliver(
    store: &Store,
    task: &mut Task,
    transport: &dyn Transport,
) -> Result<(), String> {
    if task.stage == Stage::Delivered {
        return Ok(());
    }
    if task.stage != Stage::ReadyToDeliver || task.chunks.is_empty() {
        return Err("relay has no prepared answer".into());
    }
    while task.receipts.len() < task.chunks.len() {
        let id = transport.text(task, task.receipts.len()).await?;
        task.confirm_text(id);
        store.save(task).map_err(|e| e.to_string())?;
    }
    while task.file_receipts.len() < task.attachments.len() {
        let index = task.file_receipts.len();
        let receipt = if task.file_uploading {
            // Recovery found a send with no recorded outcome.
            None
        } else {
            if task.file_retry_at.is_some_and(|at| at > chrono::Utc::now()) {
                return Err("waiting for Telegram retry_after".into());
            }
            task.file_retry_at = None;
            task.file_uploading = true;
            store.save(task).map_err(|e| e.to_string())?;
            match transport.file(task, index).await {
                Ok(id) => id,
                Err(e) => {
                    task.file_uploading = false;
                    task.file_retry_at = super::outbound::document_retry_at(&e);
                    store.save(task).map_err(|e| e.to_string())?;
                    return Err(e.to_string());
                }
            }
        };
        task.file_uploading = false;
        task.finish_file(receipt);
        store.save(task).map_err(|e| e.to_string())?;
        if receipt.is_none() {
            transport.unknown_file_notice(task, index).await;
        }
    }
    Ok(())
}

/// Re-check identity and all involved boundaries before loading cached output
/// into a model or delivering it. Revoked grants are parked, never replayed.
pub fn authorized(task: &Task, services: &BotServices) -> bool {
    has_current_access(task, &services.roles, &services.agents)
}

pub fn has_current_access(
    task: &Task,
    roles: &std::collections::HashMap<String, crate::config::RoleSpec>,
    agents: &[crate::agents::LoadedAgent],
) -> bool {
    use crate::router::boundary::{BoundaryVerdict, check_role};
    matches!(super::role_resolver::resolve_role(task.origin.chat_id,task.origin.user_id,roles),
        super::role_resolver::RoleResolution::Known{name,..} if name==task.origin.role)
        && agents
            .iter()
            .find(|a| a.handle.name == task.origin.requester)
            .is_some_and(|a| check_role(a, &task.origin.role) == BoundaryVerdict::Allowed)
        && task.asks.iter().enumerate().all(|(i, ask)| {
            if i >= task.results.len() {
                return true;
            }
            match task.granted.get(i) {
                Some(false) => true, // a canned denial, never target memory
                Some(true) => agents
                    .iter()
                    .find(|a| a.handle.name == ask.target_agent)
                    .is_some_and(|a| check_role(a, &task.origin.role) == BoundaryVerdict::Allowed),
                None => false, // malformed provenance must fail closed
            }
        })
}

/// Split before journalling, so each Telegram receipt maps to one bounded
/// message. The first prefix is a truthful agent label, not a guessed model.
pub fn chunks(text: &str, agent: &str) -> Vec<String> {
    let mut parts = super::tg_sender::split_on_marker(text);
    if let Some(first) = parts.first_mut() {
        *first = format!("[{agent}]\n{first}");
    }
    parts
        .into_iter()
        .flat_map(|s| {
            super::tg_sender::split_text(
                &s,
                super::tg_sender::MAX_CHARS_PER_MSG,
                super::tg_sender::MAX_CHARS_PER_MSG,
            )
        })
        .collect()
}

pub async fn recover(store: &Store, task: &mut Task, services: &BotServices) -> Result<(), String> {
    if !authorized(task, services) {
        task.stage = Stage::Parked;
        task.last_error = Some("source identity or cross-agent access changed".into());
        store.save(task).map_err(|e| e.to_string())?;
        return Err("relay recovery stopped by current boundary".into());
    }
    recover_answer(
        store,
        task,
        &services.agents,
        services.dispatcher.as_ref(),
        &services.reviewer,
    )
    .await
}

async fn recover_answer(
    store: &Store,
    task: &mut Task,
    agents: &[crate::agents::LoadedAgent],
    dispatcher: &dyn super::dispatcher::AgentDispatcher,
    reviewer: &crate::reviewer::Reviewer,
) -> Result<(), String> {
    if task.stage == Stage::Asking {
        // A killed worker's external side effects are unknown. Never launch it
        // again automatically. Preserve completed replies and tell the parent
        // exactly which answers were not obtained.
        while task.results.len() < task.asks.len() {
            let ask = &task.asks[task.results.len()];
            task.results.push(format!(
                "詢問 {}：{}。處理中斷，尚未取得答覆；請明示此限制，不可推測。",
                ask.target_agent, ask.question
            ));
            task.granted.push(false);
        }
        task.stage = Stage::ResultsReady;
        store.save(task).map_err(|e| e.to_string())?;
    }
    if task.stage == Stage::ResultsReady {
        let requester = agents
            .iter()
            .find(|a| a.handle.name == task.origin.requester)
            .ok_or("requesting agent missing")?;
        let effort = super::effort::EffortLevel::from_u8(task.effort).unwrap_or_default();
        // Recovery uses an isolated original agent session as well: a newly
        // active conversation must not be overwritten by an old continuation.
        let response = dispatcher
            .dispatch_ephemeral(requester, &task.origin.role, &task.prompt(), effort)
            .await
            .map_err(|e| e.to_string())?;
        task.integrated = Some(super::cross_agent::extract_ask_markers(&response.text).0);
        task.stage = Stage::Integrated;
        store.save(task).map_err(|e| e.to_string())?;
    }
    if task.stage == Stage::Integrated {
        let requester = agents
            .iter()
            .find(|a| a.handle.name == task.origin.requester)
            .ok_or("requester missing")?;
        let processed = super::agent_reply::process(
            task.integrated.as_deref().unwrap_or_default(),
            chrono::Utc::now(),
            0,
            Some(&requester.handle.repo_path),
        );
        if processed.text.trim().is_empty() {
            return Err("empty recovered answer".into());
        }
        if reviewer
            .review(&crate::reviewer::ReviewRequest {
                text: &processed.text,
                agent: requester,
                destination_role: &task.origin.role,
            })
            .verdict
            == crate::reviewer::Verdict::Block
        {
            task.stage = Stage::Parked;
            task.last_error = Some("recovered answer blocked by boundary/PII review".into());
            store.save(task).map_err(|e| e.to_string())?;
            return Err("recovered answer blocked by boundary/PII review".into());
        }
        // Do not replay remember/schedule/tool side effects during recovery.
        // Only the answer and validated attachments enter the delivery ledger.
        task.prepare(
            chunks(&processed.text, &task.origin.requester),
            processed.attachments,
        );
        store.save(task).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    struct Fake {
        calls: Mutex<Vec<usize>>,
        fail: Mutex<bool>,
    }
    #[async_trait::async_trait]
    impl Transport for Fake {
        async fn text(&self, _: &Task, index: usize) -> Result<i32, String> {
            self.calls.lock().unwrap().push(index);
            if index == 1 && *self.fail.lock().unwrap() {
                return Err("offline".into());
            }
            Ok(100 + index as i32)
        }
        async fn unknown_file_notice(&self, _: &Task, _: usize) {
            unreachable!()
        }
        async fn file(&self, _: &Task, _: usize) -> Result<Option<i32>, RequestError> {
            unreachable!()
        }
    }
    #[tokio::test]
    async fn send_failure_keeps_pending_and_restart_only_sends_missing_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let origin = super::super::relay_tasks::Origin {
            chat_id: -10,
            thread_id: Some(4),
            message_id: 1,
            user_id: None,
            role: "owner".into(),
            requester: "travel".into(),
            question: "q".into(),
        };
        let mut task = Task::new(origin, String::new(), vec![], 3);
        task.prepare(vec!["one".into(), "two".into()], vec![]);
        store.save(&task).unwrap();
        let fake = Fake {
            calls: Mutex::new(vec![]),
            fail: Mutex::new(true),
        };
        assert!(deliver(&store, &mut task, &fake).await.is_err());
        assert_eq!(task.stage, Stage::ReadyToDeliver);
        let mut restored = store.load(&task.origin.id()).unwrap().unwrap();
        *fake.fail.lock().unwrap() = false;
        deliver(&store, &mut restored, &fake).await.unwrap();
        deliver(&store, &mut restored, &fake).await.unwrap();
        assert_eq!(*fake.calls.lock().unwrap(), vec![0, 1, 1]);
        assert_eq!(restored.stage, Stage::Delivered);
    }
    fn recovered_task() -> Task {
        let mut t = Task::new(
            super::super::relay_tasks::Origin {
                chat_id: -10,
                thread_id: Some(4),
                message_id: 5,
                user_id: Some(7),
                role: "owner".into(),
                requester: "source".into(),
                question: "original-question".into(),
            },
            "previous-answer".into(),
            vec![super::super::cross_agent::AskRequest {
                target_agent: "target".into(),
                question: "q".into(),
            }],
            3,
        );
        t.results.push("target-result".into());
        t.granted.push(true);
        t.stage = Stage::ResultsReady;
        t
    }
    fn agents(dir: &std::path::Path) -> Vec<crate::agents::LoadedAgent> {
        ["source", "target"]
            .into_iter()
            .map(|name| crate::agents::LoadedAgent {
                handle: crate::agents::AgentHandle {
                    name: name.into(),
                    repo_path: dir.into(),
                },
                boundary: crate::config::BoundarySpec {
                    allowed_roles: vec!["owner".into()],
                    ..Default::default()
                },
                persistent_session: true,
                routing: Default::default(),
                thread_id: 4,
            })
            .collect()
    }
    struct RecoveryDispatcher(std::sync::Mutex<Vec<(String, String)>>);
    #[async_trait::async_trait]
    impl super::super::dispatcher::AgentDispatcher for RecoveryDispatcher {
        async fn dispatch(
            &self,
            _: &crate::agents::LoadedAgent,
            _: &str,
            _: &str,
        ) -> Result<super::super::dispatcher::AgentResponse, super::super::dispatcher::DispatchError>
        {
            panic!("recovery must not touch persistent conversation")
        }
        async fn dispatch_ephemeral(
            &self,
            agent: &crate::agents::LoadedAgent,
            _: &str,
            text: &str,
            _: super::super::effort::EffortLevel,
        ) -> Result<super::super::dispatcher::AgentResponse, super::super::dispatcher::DispatchError>
        {
            self.0
                .lock()
                .unwrap()
                .push((agent.handle.name.clone(), text.into()));
            Ok(super::super::dispatcher::AgentResponse::text_only(
                "complete answer",
            ))
        }
    }
    #[tokio::test]
    async fn saved_result_recovers_original_agent_without_reasking_target() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let task = recovered_task();
        store.save(&task).unwrap();
        let mut restored = store.load(&task.origin.id()).unwrap().unwrap();
        let dispatcher = RecoveryDispatcher(Default::default());
        recover_answer(
            &store,
            &mut restored,
            &agents(dir.path()),
            &dispatcher,
            &crate::reviewer::Reviewer::new(vec![]),
        )
        .await
        .unwrap();
        assert_eq!(restored.stage, Stage::ReadyToDeliver);
        let calls = dispatcher.0.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "source");
        for item in ["original-question", "previous-answer", "target-result"] {
            assert!(calls[0].1.contains(item));
        }
    }
    #[test]
    fn revoked_identity_and_target_access_never_replay_cached_private_results() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = agents(dir.path());
        let mut task = recovered_task();
        let mut roles = std::collections::HashMap::new();
        roles.insert(
            "owner".into(),
            crate::config::RoleSpec {
                chat_id: -10,
                user_id: Some(7),
                ..Default::default()
            },
        );
        assert!(has_current_access(&task, &roles, &a));
        task.origin.user_id = Some(8);
        assert!(!has_current_access(&task, &roles, &a));
        task.origin.user_id = Some(7);
        a[1].boundary.allowed_roles.clear();
        assert!(!has_current_access(&task, &roles, &a));
        task.granted.clear();
        assert!(
            !has_current_access(&task, &roles, &a),
            "missing grant cannot authorize cached data"
        );
        task.granted.push(false);
        assert!(
            has_current_access(&task, &roles, &a),
            "canned denial contains no private target result"
        );
    }
    #[tokio::test]
    async fn interrupted_worker_recovers_an_explicit_partial_answer_without_reexecution() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let mut task = recovered_task();
        task.stage = Stage::Asking;
        task.results.clear();
        task.granted.clear();
        let dispatcher = RecoveryDispatcher(Default::default());
        recover_answer(
            &store,
            &mut task,
            &agents(dir.path()),
            &dispatcher,
            &crate::reviewer::Reviewer::new(vec![]),
        )
        .await
        .unwrap();
        assert_eq!(task.granted, vec![false]);
        assert!(task.results[0].contains("尚未取得答覆"));
        assert_eq!(
            dispatcher.0.lock().unwrap().len(),
            1,
            "only source continuation runs"
        );
    }
}
