
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::agents::{AgentHandle, LoadedAgent};
use crate::audit::writer::{AuditEvent, AuditSink};
use crate::audit::EventType;
use crate::bot::dispatcher::{AgentDispatcher, DispatchError};
use crate::config::{AgentRouting, BoundarySpec};
use crate::topics::{self, ActiveTopic};

/// Outcome of an ephemeral-topic dispatch.
#[derive(Debug, Clone)]
pub struct TopicDispatchOutcome {
    /// Reply text to send back to the TG topic thread.
    pub reply: String,
    /// Synthetic agent name (`topic:<topic.name>`) — useful for audit/log
    /// output so it's clear this didn't come from a real registered agent.
    pub agent_name: String,
    /// Model the dispatcher actually used (from `AgentResponse.actual_model`).
    /// Propagated so the reply tag stays accurate even for topic-isolated
    /// dispatches.
    pub actual_model: Option<String>,
}

/// Errors specific to the topic-isolated dispatch path.
#[derive(Debug, thiserror::Error)]
pub enum TopicDispatchError {
    /// Underlying dispatcher (claude/codex/openai) failed.
    #[error("dispatcher: {0}")]
    Dispatch(#[from] DispatchError),
    /// Failed to read or write the topic's notes file.
    #[error("notes IO: {0}")]
    Notes(#[from] topics::NotesError),
}

/// The name an ephemeral topic's agent goes by.
pub fn topic_agent_name(topic_name: &str) -> String {
    format!("topic:{topic_name}")
}

/// Build a synthetic `LoadedAgent` rooted in the topic's folder. Public for
/// tests; production callers should go through [`dispatch_topic_inbound`].
pub fn synthesize_topic_agent(topic: &ActiveTopic, topic_dir: PathBuf) -> LoadedAgent {
    LoadedAgent {
        handle: AgentHandle {
            name: topic_agent_name(&topic.name),
            repo_path: topic_dir,
        },
        boundary: BoundarySpec::default(),
        // Persistent so the CLI session retains short-term context across
        // turns. The notes file is the long-term backup.
        persistent_session: true,
        routing: AgentRouting::default(),
        thread_id: topic.thread_id as i64,
    }
}

/// Run an inbound message through the isolated topic path:
///   1. append the user message to `topics/<name>/notes.md`
///   2. dispatch via the synthetic agent (router/reviewer NOT involved)
///   3. append the reply to notes
///   4. emit a `dispatch` audit event so the trail still exists
///
/// `data_dir` is `$KAGE_V3_DATA_DIR`; `topic_dir` is derived as
/// `data_dir/topics/<topic.name>/` and must already exist (created by
/// `Registry::add`). Audit is required so the bypass is still observable —
/// "isolated from router" is not "invisible to operator".
pub async fn dispatch_topic_inbound(
    topic: &ActiveTopic,
    data_dir: &Path,
    role: &str,
    text: &str,
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
) -> Result<TopicDispatchOutcome, TopicDispatchError> {
    dispatch_topic_inbound_with_context(topic, data_dir, role, text, dispatcher, audit, None).await
}

pub(crate) async fn dispatch_topic_inbound_with_context(
    topic: &ActiveTopic,
    data_dir: &Path,
    role: &str,
    text: &str,
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
    proactive_source: Option<&crate::proactive::Source>,
) -> Result<TopicDispatchOutcome, TopicDispatchError> {
    let topic_dir = data_dir.join(topics::TOPICS_DIR).join(&topic.name);

    let synthetic = synthesize_topic_agent(topic, topic_dir.clone());
    let _agent_turn = crate::bot::agent_turn::acquire(&synthetic.handle).await?;

    // 1. Note the inbound — gives the dispatcher the latest user prompt
    //    even if its CLI session was purged between turns.
    topics::append_note(&topic_dir, role, text)?;

    // 2. Dispatch while holding the topic session lease.

    let proactive_hint = proactive_source.and_then(|source| {
        crate::proactive::interactive_runtime().map(|runtime| {
            runtime.turn_context(&synthetic.handle.name, source, chrono::Utc::now())
        })
    }).unwrap_or_default();
    // A topic's agent can start step cards, so it is shown where they stand
    // and why one was refused, as any agent is at the top of its turn.
    let mut own_state = crate::bot::step_cards::status_lines(&synthetic.handle.name, chrono::Utc::now());
    own_state.push_str(&crate::bot::pipeline::format_cron_notices(&topic_dir).unwrap_or_default());
    let own_state = match own_state.trim() {
        "" => String::new(),
        lines => format!("{lines}\n\n=== USER ===\n"),
    };
    let dispatch_start = chrono::Utc::now();
    let response = dispatcher.dispatch(&synthetic, role, &format!("{proactive_hint}{own_state}{text}")).await?;
    let dispatch_ms = (chrono::Utc::now() - dispatch_start).num_milliseconds();

    // 3. Persist the agent's reply without open-loop control lines.
    let (note, _) = crate::proactive::extract_markers(&response.text);
    topics::append_note(&topic_dir, "agent", &note)?;

    // 4. Audit — same shape as a normal Dispatch event but tagged with the
    //    synthetic agent name so post-hoc queries can filter ephemeral
    //    traffic.
    let agent_name = synthetic.handle.name.clone();
    let _ = audit.append(&AuditEvent {
        ts: chrono::Utc::now(),
        event_type: EventType::Dispatch,
        agent: Some(agent_name.clone()),
        source_role: Some(role.to_string()),
        data: json!({
            "kind": "topic_isolated",
            "topic_name": topic.name,
            "thread_id": topic.thread_id,
            "duration_ms": dispatch_ms,
            "reply_len": response.text.len(),
        }),
    });

    Ok(TopicDispatchOutcome {
        actual_model: response.actual_model.clone(),
        reply: response.text,
        agent_name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::FileAuditWriter;
    use crate::bot::dispatcher::MockDispatcher;
    use chrono::Utc;
    use std::fs;
    use tempfile::TempDir;

    fn fixture(text_back: &str) -> (TempDir, ActiveTopic, MockDispatcher, FileAuditWriter) {
        let dir = TempDir::new().unwrap();
        let topic = ActiveTopic {
            name: "travel_planning".into(),
            thread_id: 47,
            created_at: Utc::now(),
        };
        // Topic folder must exist before dispatch_topic_inbound runs (in
        // production Registry::add creates it).
        let topic_dir = dir.path().join(topics::TOPICS_DIR).join(&topic.name);
        fs::create_dir_all(&topic_dir).unwrap();
        let dispatcher = MockDispatcher::returning(text_back);
        let audit = FileAuditWriter::new(dir.path().join("audit")).unwrap();
        (dir, topic, dispatcher, audit)
    }

    #[tokio::test]
    async fn dispatch_writes_inbound_and_reply_to_notes() {
        let (dir, topic, dispatcher, audit) = fixture("好的，我幫你查");
        let outcome = dispatch_topic_inbound(
            &topic,
            dir.path(),
            "owner",
            "明天有沒有空房",
            &dispatcher,
            &audit,
        )
        .await
        .unwrap();
        assert_eq!(outcome.reply, "好的，我幫你查");
        assert_eq!(outcome.agent_name, "topic:travel_planning");

        let notes = fs::read_to_string(
            dir.path().join(topics::TOPICS_DIR).join(&topic.name).join("notes.md"),
        )
        .unwrap();
        assert!(notes.contains("明天有沒有空房"), "notes missing user msg: {notes}");
        assert!(notes.contains("好的，我幫你查"), "notes missing reply: {notes}");
    }

    struct Capturing(std::sync::Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl AgentDispatcher for Capturing {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            text: &str,
        ) -> Result<crate::bot::dispatcher::AgentResponse, crate::bot::dispatcher::DispatchError> {
            self.0.lock().unwrap().push(text.to_string());
            Ok(crate::bot::dispatcher::AgentResponse { text: "ok".into(), actual_model: None })
        }
    }

    /// A topic's agent is shown where its step cards stand and why one was
    /// refused, ahead of what the person wrote; with neither, the text it
    /// gets is what the person wrote and nothing more.
    #[tokio::test]
    async fn a_topic_turn_shows_its_agent_its_step_cards_and_a_refused_one() {
        use crate::bot::step_cards;
        let _guard = step_cards::TEST_LOCK.lock().await;
        let dir = TempDir::new().unwrap();
        let topic = ActiveTopic { name: "steps_demo".into(), thread_id: 48, created_at: Utc::now() };
        let topic_dir = dir.path().join(topics::TOPICS_DIR).join(&topic.name);
        fs::create_dir_all(&topic_dir).unwrap();
        let audit = FileAuditWriter::new(dir.path().join("audit")).unwrap();
        let seen = Capturing(std::sync::Mutex::new(Vec::new()));

        dispatch_topic_inbound(&topic, dir.path(), "owner", "先問一句", &seen, &audit).await.unwrap();
        assert_eq!(seen.0.lock().unwrap()[0], "先問一句");

        let script = step_cards::parse_script("title: 示範\nsteps:\n  - text: 第一步\n  - text: 第二步\n").unwrap();
        let card = step_cards::queue(&topic_agent_name(&topic.name), "steps.yaml", script, Utc::now()).unwrap();
        assert_eq!(step_cards::take_queued(std::slice::from_ref(&card.id)).len(), 1);
        crate::cron::scheduler::append_notice_line(&topic_dir, &step_cards::failure_notice("other.yaml", "步數不對"));
        dispatch_topic_inbound(&topic, dir.path(), "owner", "做到哪了", &seen, &audit).await.unwrap();
        let prompt = seen.0.lock().unwrap()[1].clone();
        let cards_at = prompt.find("「示範」進行中，第 1／2 步").unwrap_or_else(|| panic!("{prompt}"));
        let refused_at = prompt.find("other.yaml").unwrap_or_else(|| panic!("{prompt}"));
        let user_at = prompt.find("=== USER ===\n做到哪了").unwrap_or_else(|| panic!("{prompt}"));
        assert!(cards_at < user_at && refused_at < user_at && prompt.ends_with("做到哪了"), "{prompt}");
        step_cards::press(&card.id, 0, step_cards::Action::Stop, "Robin", None, Utc::now()).unwrap();
    }

    #[tokio::test]
    async fn synthetic_agent_has_topic_prefixed_name() {
        let topic_dir = PathBuf::from("/tmp/foo");
        let topic = ActiveTopic {
            name: "scratch".into(),
            thread_id: 5,
            created_at: Utc::now(),
        };
        let agent = synthesize_topic_agent(&topic, topic_dir.clone());
        assert_eq!(agent.handle.name, "topic:scratch");
        assert_eq!(agent.handle.repo_path, topic_dir);
        assert!(agent.persistent_session, "topics rely on session continuity");
        // Default boundary — no allowed_roles list; access control belongs to TG.
        assert!(agent.boundary.allowed_roles.is_empty());
        assert!(agent.boundary.cannot_share_with.is_empty());
    }

    #[tokio::test]
    async fn dispatch_audits_isolated_event() {
        let (dir, topic, dispatcher, audit) = fixture("noted");
        dispatch_topic_inbound(&topic, dir.path(), "owner", "ping", &dispatcher, &audit)
            .await
            .unwrap();

        // Find audit jsonl and assert the kind=topic_isolated event landed.
        let raw = dir.path().join("audit").join("raw");
        let mut found = false;
        for entry in fs::read_dir(&raw).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                let txt = fs::read_to_string(&p).unwrap();
                if txt.contains("topic_isolated") && txt.contains("topic:travel_planning") {
                    found = true;
                    break;
                }
            }
        }
        assert!(found, "expected isolated dispatch audit event");
    }
}
