
use std::path::PathBuf;

use crate::agents::LoadedAgent;
use crate::audit::writer::AuditSink;
use crate::bot::dispatcher::{AgentDispatcher, AgentResponse, DispatchError};
use crate::bot::effort::EffortLevel;
use crate::bot::self_schedule::SelfScheduleRequest;

/// A broadcast reply after the full shared chain has run.
///
/// Everything in here still has to be *acted on* by the caller — returning
/// `remembered` without writing it, or `attachments` without sending them,
/// is the "stripped but dropped" failure this module exists to prevent. The
/// call-site tests in `teloxide_runner` assert each consumer by name.
#[derive(Debug)]
pub(crate) struct ProcessedBroadcastReply {
    /// Marker-stripped, post-relay reply text. This is the version the
    /// pipeline records in conversation-log and the version the HTML
    /// overflow fallback should render.
    pub text: String,
    /// Stray words removed from the final broadcast reply.
    pub stray_removed: usize,
    /// What actually goes to Telegram, in order. Split per the pipeline's
    /// rules (manual `[KAGE_SPLIT]`, then the #98 auto-split heuristic).
    /// A rejected `[KAGE_SCHEDULE]` is reported at the end of the last
    /// chunk — a booking the agent believes exists must not fail silently.
    pub chunks: Vec<String>,
    /// Files the reply asked to send (`[KAGE_SEND_FILE]` + mentioned files).
    pub attachments: Vec<PathBuf>,
    /// Notes to persist (`[KAGE_REMEMBER]`).
    pub remembered: Vec<String>,
    /// Follow-up turns to book (`[KAGE_SCHEDULE]`).
    pub scheduled: Vec<SelfScheduleRequest>,
    /// Model that produced the final text — post-relay, so an integrated
    /// reply reports the model that wrote the integration.
    pub actual_model: Option<String>,
}

/// Run a `/broadcast` dispatch result through the same post-processing the
/// interactive pipeline applies, in the same order: cross-agent relay →
/// shared marker processor → split.
///
/// `already_pending` inside is 0 for the same reason as the pipeline call:
/// the real cap is enforced by `CronStore::add_self_scheduled` under the
/// lock, where the true count lives.
///
/// Errors are the reintegration dispatch failing — the caller should treat
/// that like any other dispatch failure for this agent.
pub(crate) async fn process_broadcast_reply(
    response: AgentResponse,
    agent: &LoadedAgent,
    source_role: &str,
    effort: EffortLevel,
    agents: &[LoadedAgent],
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
    in_flight: Option<&crate::bot::in_flight::InFlightRegistry>,
) -> Result<ProcessedBroadcastReply, DispatchError> {
    // 1. Cross-agent ask relay + reintegration — no-op without `[KAGE_ASK]`,
    //    one extra dispatch of the same agent with it (pipeline order: the
    //    relay runs first so the integrated reply's own markers are the ones
    //    the processor strips).
    let response = crate::bot::cross_agent::relay_and_reintegrate(
        response,
        agent,
        source_role,
        effort,
        agents,
        dispatcher,
        audit,
        in_flight,
    )
    .await?;
    let actual_model = response.actual_model.clone();

    // 2. The one shared marker processor. `already_pending` = 0 like every
    //    other caller; the real cap lives in `CronStore::add_self_scheduled`.
    let processed = crate::bot::agent_reply::process(
        &response.text,
        chrono::Utc::now(),
        0,
        Some(agent.handle.repo_path.as_path()),
    );
    let text = processed.text;

    // 3. Split per the pipeline's rules (manual markers, then the #98
    //    auto-split heuristic).
    let mut chunks = crate::bot::pipeline::split_reply(&text);

    for r in &processed.schedule_rejects {
        tracing::warn!(
            target: "kage::bot::broadcast",
            agent = %agent.handle.name,
            "rejected a [KAGE_SCHEDULE] marker: {}",
            r.explain()
        );
    }
    let reject_note = crate::bot::self_schedule::describe_rejects(&processed.schedule_rejects);
    if !reject_note.is_empty() {
        match chunks.last_mut() {
            Some(last) => *last = format!("{}\n\n{reject_note}", last.trim_end()),
            None => chunks.push(reject_note),
        }
    }

    Ok(ProcessedBroadcastReply {
        text,
        stray_removed: processed.stray_removed,
        chunks,
        attachments: processed.attachments,
        remembered: processed.remembered,
        scheduled: processed.scheduled,
        actual_model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::audit::writer::FileAuditWriter;
    use crate::config::BoundarySpec;
    use async_trait::async_trait;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    /// Counts dispatches so tests can assert whether the relay's
    /// reintegration turn actually ran.
    struct CountingDispatcher {
        reply: String,
        calls: AtomicUsize,
    }

    impl CountingDispatcher {
        fn returning(reply: &str) -> Self {
            Self {
                reply: reply.to_string(),
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl AgentDispatcher for CountingDispatcher {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(AgentResponse {
                text: self.reply.clone(),
                actual_model: Some("mock-integrator".into()),
            })
        }
    }

    fn agent_in(root: &Path, name: &str) -> LoadedAgent {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SUMMARY.md"), format!("{name} 的摘要內容")).unwrap();
        LoadedAgent {
            handle: AgentHandle {
                name: name.into(),
                repo_path: dir,
            },
            boundary: BoundarySpec {
                allowed_roles: vec!["owner".into()],
                cannot_share_with: vec![],
                allowed_skills: None,
            },
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    async fn run(
        reply_text: &str,
        dispatcher: &CountingDispatcher,
    ) -> ProcessedBroadcastReply {
        let agents_dir = TempDir::new().unwrap();
        let audit_dir = TempDir::new().unwrap();
        let agents = vec![
            agent_in(agents_dir.path(), "健康"),
            agent_in(agents_dir.path(), "旅遊"),
        ];
        let audit = FileAuditWriter::new(audit_dir.path()).unwrap();
        process_broadcast_reply(
            AgentResponse {
                text: reply_text.to_string(),
                actual_model: Some("origin-model".into()),
            },
            &agents[0],
            "owner",
            EffortLevel::default(),
            &agents,
            dispatcher,
            &audit,
            None,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn plain_reply_passes_through_as_one_chunk() {
        let d = CountingDispatcher::returning("不該被呼叫");
        let p = run("今天一切正常，沒有要補充的。", &d).await;
        assert_eq!(p.text, "今天一切正常，沒有要補充的。");
        assert_eq!(p.chunks, vec!["今天一切正常，沒有要補充的。".to_string()]);
        assert!(p.attachments.is_empty());
        assert!(p.remembered.is_empty());
        assert!(p.scheduled.is_empty());
        // No [KAGE_ASK] → no reintegration turn, and the original model tag
        // survives.
        assert_eq!(d.calls.load(Ordering::SeqCst), 0);
        assert_eq!(p.actual_model.as_deref(), Some("origin-model"));
    }

    #[tokio::test]
    async fn markers_are_stripped_and_collected() {
        let files = TempDir::new().unwrap();
        let attach = files.path().join("report.md");
        fs::write(&attach, "內容").unwrap();
        let d = CountingDispatcher::returning("不該被呼叫");
        let raw = format!(
            "已檢查完畢。\n\
             [KAGE_SEND_FILE:{}]\n\
             [KAGE_REMEMBER: 廣播回覆也要走後處理]\n\
             [KAGE_SCHEDULE: in=30m, do=回頭確認廣播結果]\n\
             結束。",
            attach.display()
        );
        let p = run(&raw, &d).await;
        assert!(
            !p.text.contains("[KAGE_"),
            "markers still on screen: {}",
            p.text
        );
        assert!(p.text.contains("已檢查完畢"));
        assert!(p.text.contains("結束"));
        assert_eq!(p.attachments, vec![attach]);
        assert_eq!(p.remembered, vec!["廣播回覆也要走後處理".to_string()]);
        assert_eq!(p.scheduled.len(), 1);
        assert_eq!(p.scheduled[0].instruction, "回頭確認廣播結果");
    }

    #[tokio::test]
    async fn kage_ask_is_relayed_and_reintegrated() {
        let d = CountingDispatcher::returning("整合後的完整回答");
        let p = run(
            "我需要先查一下。\n[KAGE_ASK: agent=旅遊, q=上次行程花了多少]",
            &d,
        )
        .await;
        assert_eq!(d.calls.load(Ordering::SeqCst), 2);
        assert_eq!(p.text, "整合後的完整回答");
        assert!(!p.text.contains("[KAGE_ASK"));
        // The integrated reply's model wins — it wrote the final text.
        assert_eq!(p.actual_model.as_deref(), Some("mock-integrator"));
    }

    #[tokio::test]
    async fn split_marker_becomes_send_chunks() {
        let d = CountingDispatcher::returning("不該被呼叫");
        let p = run("第一段的敘述。\n[KAGE_SPLIT]\n第二段的結論。", &d).await;
        assert_eq!(
            p.chunks,
            vec!["第一段的敘述。".to_string(), "第二段的結論。".to_string()]
        );
    }

    #[tokio::test]
    async fn schedule_reject_reaches_the_last_chunk() {
        let d = CountingDispatcher::returning("不該被呼叫");
        let p = run(
            "先講正文。\n[KAGE_SCHEDULE: in=改天吧, do=某件事]",
            &d,
        )
        .await;
        assert!(p.scheduled.is_empty());
        let last = p.chunks.last().expect("at least one chunk");
        assert!(
            last.contains("沒有全部成立"),
            "a rejected booking must be reported in what gets sent, not only logged: {last}"
        );
        // The conversation-log / fallback text stays the pipeline's version —
        // the reject note is delivery-side, exactly like pipeline warnings.
        assert!(!p.text.contains("沒有全部成立"));
    }

    #[test]
    fn the_helper_runs_relay_then_shared_processor_then_split() {
        let src = include_str!("broadcast_reply.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let relay = body
            .find("cross_agent::relay_and_reintegrate(")
            .expect("broadcast post-processing must run the [KAGE_ASK] relay");
        let process = body
            .find("agent_reply::process(")
            .expect("broadcast post-processing must run the one shared marker processor");
        let split = body
            .find("split_reply(")
            .expect("broadcast post-processing must apply the pipeline's split rules");
        assert!(
            relay < process,
            "relay must run before marker stripping, or the reintegrated \
             reply's own markers survive (pipeline order)"
        );
        assert!(
            process < split,
            "split runs on the cleaned text, exactly like the pipeline"
        );
    }
}
