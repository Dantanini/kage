//! Agent dispatcher — given a routed agent + inbound text, produce the agent's
//! reply. This is where Claude Agent SDK / Codex / external LLM gets called.
//!
//! For v1 we expose only the trait + a `MockDispatcher` for tests. The real
//! Agent SDK invocation (subprocess + persistent session, Stop hook wiring)
//! lands at deployment time — the trait shape is intentionally narrow so the
//! pipeline does not depend on any specific runtime.

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::agents::LoadedAgent;
use crate::bot::effort::EffortLevel;

/// The CLI a dispatcher starts for its turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliRun {
    /// Whose CLI it is.
    pub vendor: crate::bot::vendor::Vendor,
    /// What the dispatcher starts: a bare name is looked up on `PATH` the way
    /// `Command::new` does.
    pub program: std::path::PathBuf,
    /// Whether the process the next turn runs on is the installed version:
    /// `Some(true)` for a process started per turn, `Some(false)` for a
    /// long-lived one whose executable has since been replaced, `None` when
    /// that cannot be told.
    pub runs_installed: Option<bool>,
}

/// Handle returned by [`AgentDispatcher::dispatch_streaming`].
///
/// `chunks` carries incremental deltas as the model generates — the stream
/// pump throttles and forwards these to TG via `sendMessageDraft` /
/// `editMessageText`. `completion` finishes once the dispatcher subprocess
/// exits, yielding the final [`AgentResponse`] (full text + actual_model
/// for the reply tag).
///
/// Default dispatcher impl returns a one-shot stream — `dispatch` runs to
/// completion first, then the whole reply is sent as a single chunk.
/// Dispatchers with native streaming (codex `--json` event stream, claude
/// `--output-format stream-json`) override the trait method to forward
/// per-token deltas.
pub struct StreamingHandle {
    /// Incremental reply deltas. Channel closes when generation finishes.
    pub chunks: mpsc::Receiver<Result<String, DispatchError>>,
    /// Optional progress/commentary text kept separate from the formal reply.
    /// Providers that expose message roles/phases (currently Codex app-server)
    /// populate this channel; the Telegram pump renders it as one readable
    /// message before starting the final-answer message. Providers without
    /// that metadata leave it as `None` and keep their existing behavior.
    pub commentary: Option<mpsc::Receiver<Result<String, DispatchError>>>,
    /// #86 v1: vendor-agnostic phase events (tool calls / reasoning /
    /// file writes). `None` when the dispatcher doesn't surface phases
    /// (claude_cli / gemini_cli today). Receivers drain in their own
    /// task and forward to [`DispatchObserver::on_phase`].
    pub phases: Option<mpsc::Receiver<PhaseEvent>>,
    pub reasoning: Option<mpsc::Receiver<Result<String, DispatchError>>>,
    /// Completion future — yields the canonical [`AgentResponse`] (full
    /// text + actual_model) once the dispatcher subprocess exits.
    pub completion: JoinHandle<Result<AgentResponse, DispatchError>>,
}

impl StreamingHandle {
    /// Join cleanup before returning either output or a stream error. The
    /// completion owns the remote turn's routes/process and timeout budget;
    /// detaching it lets overflow recovery race with that old owner. A failed
    /// stop takes precedence over an overflow: recovery must not reuse a turn
    /// whose execution has not been confirmed stopped.
    pub(crate) async fn finish<T: Default>(
        agent: &str,
        streamed: Result<T, DispatchError>,
        completion: JoinHandle<Result<AgentResponse, DispatchError>>,
    ) -> Result<(T, AgentResponse), DispatchError> {
        let response = completion.await.map_err(|e| DispatchError::Backend {
            agent: agent.to_string(),
            message: format!("completion join: {e}"),
        })?;
        combine_outcome(agent, streamed, response)
    }

    /// Collect a stream for a batch caller (broadcast, relay, or admin).
    /// Unused side channels must close before reading any answer: a single
    /// SDK reader can publish all of them and would otherwise deadlock.
    pub async fn collect_response(self, agent: &str) -> Result<AgentResponse, DispatchError> {
        // No `..`: adding another channel requires an explicit decision here.
        let StreamingHandle { mut chunks, commentary, phases, reasoning, completion } = self;
        drop(commentary);
        drop(phases);
        drop(reasoning);
        let mut full = String::new();
        let mut stream_result = Ok(());
        while let Some(item) = chunks.recv().await {
            match item {
                Ok(text) => full.push_str(&text),
                Err(err) => { stream_result = Err(err); break; }
            }
        }
        // A producer may be waiting to send more output while it stops.
        drop(chunks);
        let (_, response) = Self::finish(agent, stream_result, completion).await?;
        Ok(AgentResponse {
            text: if full.is_empty() { response.text } else { full },
            actual_model: response.actual_model,
        })
    }
}

/// What a streamed turn amounts to: the stream's result together with the
/// completion's, in the order of precedence the user sees. One function, so
/// whoever judges the turn (the pipeline, the CLI version watch) reads the
/// same outcome.
pub(crate) fn combine_outcome<T: Default>(
    agent: &str,
    streamed: Result<T, DispatchError>,
    response: Result<AgentResponse, DispatchError>,
) -> Result<(T, AgentResponse), DispatchError> {
    match (streamed, response) {
        (_, Err(error @ (DispatchError::Cancelled(_) | DispatchError::StopUnconfirmed { .. }))) => Err(error),
        (Err(DispatchError::NoOutput { .. }), Err(specific)) => Err(specific),
        // The model did answer; it just never streamed. Deliver the
        // answer instead of failing a turn that succeeded.
        (Err(DispatchError::NoOutput { .. }), Ok(response)) if !response.text.trim().is_empty() => {
            Ok((T::default(), response))
        }
        // Nothing streamed, nothing returned, nothing failed: say exactly
        // that, against the real agent instead of the pump's placeholder.
        (Err(DispatchError::NoOutput { vendor, .. }), Ok(_)) => {
            Err(DispatchError::NoOutput { agent: agent.to_string(), vendor })
        }
        // Preserve the stream's specific reason (for example UpstreamBusy)
        // instead of replacing it with a generic process-exit diagnostic.
        (streamed, response) => Ok((streamed?, response?)),
    }
}

/// Reply produced by an agent.
#[derive(Debug, Clone)]
pub struct AgentResponse {
    /// Reply text to send back to the user.
    pub text: String,
    pub actual_model: Option<String>,
}

impl AgentResponse {
    /// Build an [`AgentResponse`] with just text — the dispatcher will
    /// fall back to its `model_label()` for the reply tag.
    pub fn text_only(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            actual_model: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// Each dispatch is a brand-new conversation.
    Stateless,
    /// Session survives across turns but not across kage restart.
    InMemoryOnly,
    /// Session survives kage restart via on-disk state.
    PersistedToDisk,
}

impl SessionState {
    /// Human label for `/status` admin command + audit events.
    pub fn label(self) -> &'static str {
        match self {
            SessionState::Stateless => "stateless",
            SessionState::InMemoryOnly => "in-memory",
            SessionState::PersistedToDisk => "persisted-to-disk",
        }
    }
}

/// Errors from a dispatch call.
#[derive(Debug, Clone, thiserror::Error)]
pub enum DispatchError {
    /// Agent process / SDK failed.
    #[error("agent {agent} dispatch failed: {message}")]
    Backend {
        /// Agent name.
        agent: String,
        /// Underlying error description.
        message: String,
    },
    /// Agent call timed out.
    #[error("agent {0} timed out")]
    Timeout(String),
    /// The answer stream closed without a single non-empty chunk and nothing
    /// else explained why.
    ///
    /// A type of its own — not a [`Self::Backend`] string — so
    /// [`StreamingHandle::finish`] can tell "the stream was silent" from a
    /// real cause and let the completion's specific error win, and so the
    /// user-facing text never depends on matching kage's own English.
    #[error("agent {agent} produced no output{}", .vendor.as_deref().map(|v| format!(" ({v})")).unwrap_or_default())]
    NoOutput {
        /// Agent whose turn was silent. The pump does not know it and
        /// reports `<streaming>`; `finish` fills in the real name.
        agent: String,
        /// Which backend was silent, when the caller knows. He runs several.
        vendor: Option<String>,
    },
    #[error("已中斷 {0} 這一輪；已完成的操作不會自動復原，已顯示的草稿不代表排程或檔案傳送已完成")]
    Cancelled(String),
    /// The remote model has not confirmed that interruption completed.
    #[error("{agent} 中斷未獲確認，執行端可能仍在工作：{message}；禁止在此對話啟動下一輪。")]
    StopUnconfirmed {
        /// Agent whose remote turn is still uncertain.
        agent: String,
        /// Missing acknowledgement or completion evidence.
        message: String,
    },
    #[error("{vendor} was overloaded for {agent} ({attempts} attempts)")]
    UpstreamBusy {
        /// Agent whose dispatch failed.
        agent: String,
        /// Which backend was busy — he runs several.
        vendor: String,
        /// Structured category from the vendor (`overloaded`, `server_error`,
        /// …), never prose. See [`crate::bot::claude_stream`].
        category: String,
        /// How many times it was retried before giving up.
        attempts: u32,
        /// HTTP status, when there was one.
        status: Option<u64>,
    },
    #[error("agent {agent} hit {vendor} usage limit")]
    RateLimited {
        /// Agent whose dispatch was refused.
        agent: String,
        /// Which backend refused (`claude` / `codex` / …), for the user-facing
        /// notice — he runs several and needs to know which quota is gone.
        vendor: String,
        /// When the vendor says capacity returns, if it said so at all.
        /// `None` is the normal case and must not be guessed: the retry layer
        /// falls back to its own backoff rather than inventing a time.
        retry_at: Option<chrono::DateTime<chrono::Utc>>,
        /// Raw vendor text, kept for the log and for the "還有什麼線索" case.
        /// Never parsed for control flow.
        raw: String,
    },
}

impl DispatchError {
    /// Name the backend on a silent turn. Only [`Self::NoOutput`] lacks it —
    /// the pump that raises it cannot know — and a vendor already recorded
    /// is never overwritten.
    pub fn naming_vendor(self, vendor: Option<&str>) -> Self {
        match self {
            DispatchError::NoOutput { agent, vendor: None } => DispatchError::NoOutput {
                agent,
                vendor: vendor.map(str::to_string),
            },
            other => other,
        }
    }
}

/// True when `err` is a vendor usage limit.
///
/// Mirrors [`is_overflow_error`] so callers keep one shape for "classify this
/// failure". Kept as a function rather than inlining `matches!` at each call
/// site so a future variant (per-minute vs per-session limits) changes one
/// place.
pub fn is_rate_limited(err: &DispatchError) -> bool {
    matches!(err, DispatchError::RateLimited { .. })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextStatus {
    /// Tokens currently occupying the agent's session window.
    pub used_tokens: u64,
    /// Total context window for the agent's model. `0` = unknown.
    pub window_tokens: u64,
}

impl ContextStatus {
    /// Fraction of the window currently used, in `0.0..=1.0`. Returns `0.0`
    /// when the window is unknown, so an unknown window never trips the
    /// proactive gate (safe degradation).
    pub fn fill_ratio(&self) -> f32 {
        if self.window_tokens == 0 {
            0.0
        } else {
            self.used_tokens as f32 / self.window_tokens as f32
        }
    }
}

/// Outcome of an [`AgentDispatcher::compact`] attempt — tells the pipeline
/// orchestrator whether it must re-inject startup context afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionOutcome {
    /// Nothing to do — stateless/ephemeral dispatcher, or fill below the
    /// threshold. No re-inject needed.
    NoOp,
    /// Native compaction ran, but the startup context is NOT guaranteed to
    /// have survived → caller MUST call
    /// [`AgentDispatcher::reinject_startup_context`]. (codex: its summary is
    /// an opaque blob that does not preserve kage's memory layers.)
    CompactedReinjectNeeded,
    /// Native compaction ran AND the vendor re-loads the startup context
    /// itself (claude: CLAUDE.md + system prompt; gemini: GEMINI.md) → the
    /// caller may skip re-inject.
    CompactedSelfReinjected,
    /// Compaction failed (e.g. codex `context_length_exceeded` on the compact
    /// request itself). Caller falls back to a fresh session + re-inject +
    /// recovery from the conversation log.
    Failed,
}

/// Anything that can run an agent against an inbound message.
#[async_trait]
pub trait AgentDispatcher: Send + Sync {
    /// Invoke `agent` with `text` (from `source_role`). Returns the agent's
    /// raw reply — caller is responsible for review + send.
    async fn dispatch(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
    ) -> Result<AgentResponse, DispatchError>;

    async fn dispatch_with_effort(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        _effort: EffortLevel,
    ) -> Result<AgentResponse, DispatchError> {
        self.dispatch(agent, source_role, text).await
    }

    /// Run `agent` on a fresh, non-persisted thread so cron tool calls
    /// accumulate in their own throwaway thread instead of polluting the
    /// agent's conversation thread.
    ///
    /// Completion notices are handled out-of-band by the cron scheduler
    /// (a file-based `memory/briefs/.pending-notices` line the agent reads
    /// on its next real turn), so this method no longer takes a `notify_text`
    /// — its only job is a clean, stateless single turn.
    ///
    /// Default delegates to [`dispatch_with_effort`]. Only session-keeping
    /// backends override to force statelessness (never resume, never persist);
    /// stateless dispatchers and mocks keep the default and are unaffected.
    async fn dispatch_ephemeral(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
    ) -> Result<AgentResponse, DispatchError> {
        self.dispatch_with_effort(agent, source_role, text, effort).await
    }

    async fn dispatch_streaming(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
    ) -> Result<StreamingHandle, DispatchError> {
        let response = self
            .dispatch_with_effort(agent, source_role, text, effort)
            .await?;
        let (tx, rx) = mpsc::channel(2);
        let chunk_text = response.text.clone();
        let response_clone = response.clone();
        let completion = tokio::spawn(async move {
            let _ = tx.send(Ok(chunk_text)).await;
            // tx drops here → channel closes → pump finishes
            Ok::<AgentResponse, DispatchError>(response_clone)
        });
        Ok(StreamingHandle {
            chunks: rx,
            commentary: None,
            phases: None,
            reasoning: None,
            completion,
        })
    }

    /// Short identifier for the model/runtime this dispatcher uses, used by
    /// teloxide_runner to tag replies (`[<agent>#<model_label>/…] …`). Should
    /// be cheap (no LLM call); pure local data. Default impl returns
    /// `"unknown"` so existing impls compile without changes.
    fn model_label(&self) -> String {
        "unknown".to_string()
    }

    /// R29 — per-agent model label. Returns the model that would
    /// actually answer if `dispatch_*` were called with this agent.
    /// Default impl delegates to [`Self::model_label`] (correct for
    /// single-model dispatchers); [`crate::bot::DispatcherRouter`]
    /// overrides to look up the per-agent dispatcher and ask it.
    fn model_label_for(&self, _agent: &str) -> String {
        self.model_label()
    }

    fn quota_vendor_for(&self, _agent: &str) -> Option<crate::bot::vendor::Vendor> {
        None
    }

    /// Which vendor's CLI this dispatcher runs, which program it starts and
    /// whether that process runs the installed version, for
    /// [`crate::bot::cli_version`] to watch the installed version around its
    /// turns. The dispatcher knows what it starts; the tracker does not guess.
    ///
    /// Not [`Self::quota_vendor_for`]: gemini reports no quota (and must keep
    /// saying so), but it still names its vendor. Every real dispatcher
    /// answers through `Vendor::of(kind)`; the one that does not is never
    /// watched, which `the_version_contract_is_read_where_turns_are_watched`
    /// refuses.
    fn cli_run_for(&self, _agent: &str) -> Option<CliRun> {
        None
    }

    async fn refresh_quota(&self) {}

    /// Re-fetch this provider's currently selectable model list and update
    /// kage's shared picker cache. Returns `true` when a non-empty fresh list
    /// was recorded. Providers whose models are aliases or pinned in the
    /// catalog keep the default no-op.
    ///
    /// This is separate from updating the CLI binary: `/model` performs both
    /// steps in order so installing a newer CLI cannot leave the picker on an
    /// older cached list.
    async fn refresh_models(&self) -> bool {
        false
    }

    /// Per-dispatcher human label for an effort tier (e.g. codex returns
    /// `minimal`/`low`/`medium`/`high`/`xhigh`). Used in the reply tag
    /// `[<agent>#<model>/<effort_name>/<level>]` so the user can see at a
    /// glance which reasoning tier produced the answer. Default impl returns
    /// the bare `L<n>` form so legacy dispatchers don't need updating.
    fn effort_name(&self, effort: EffortLevel) -> String {
        format!("L{}", effort.as_u8())
    }

    fn effort_name_for(&self, _agent: &str, effort: EffortLevel) -> String {
        self.effort_name(effort)
    }

    fn effort_token(&self, _level: EffortLevel) -> Option<&'static str> {
        None
    }

    /// R24 Phase 3.1 — late-bind an [`ApprovalGate`] so the dispatcher
    /// can route tool requests through the TG approval flow. Default
    /// impl is a no-op for dispatchers that don't have a tool channel
    /// to gate (`claude`, `gemini`, `openai`, `local`, `mock`).
    /// `codex-app-server` overrides to plug the gate into its
    /// stdin-reader pipeline.
    async fn set_approval_gate(&self, _gate: std::sync::Arc<dyn crate::bot::approval::ApprovalGate>) {}

    fn session_state_for(&self, _agent: &LoadedAgent) -> SessionState {
        SessionState::Stateless
    }


    /// The agent's latest known context-window fill, or `None` when this
    /// dispatcher can't observe it (stateless/ephemeral, or no token signal
    /// yet). Must be CHEAP — return a cached snapshot the dispatcher's reader
    /// updated; no LLM/IO on the hot path. Default `None`, so a dispatcher
    /// without a token signal compiles unchanged and is never proactively
    /// compacted.
    fn context_status(&self, _agent: &LoadedAgent) -> Option<ContextStatus> {
        None
    }

    /// Proactive predicate: `true` when `agent` is close enough to its
    /// context window that the pipeline should compact BEFORE the next turn.
    /// Default derives from [`AgentDispatcher::context_status`] + `threshold`,
    /// so a dispatcher only has to implement the status cache. A `None` status
    /// yields `false` (never compact what we can't measure).
    fn needs_compaction(&self, agent: &LoadedAgent, threshold: f32) -> bool {
        self.context_status(agent)
            .map(|s| s.fill_ratio() >= threshold)
            .unwrap_or(false)
    }

    /// Trigger the vendor's NATIVE context compaction for `agent` and report
    /// what happened (see [`CompactionOutcome`]). Blocks until the compaction
    /// settles (or a bounded timeout). Must be safe to call when already low
    /// (returns `NoOp`). Default `Ok(NoOp)` — correct for stateless/ephemeral
    /// dispatchers, which never accumulate and so never need compaction.
    async fn compact(&self, _agent: &LoadedAgent) -> Result<CompactionOutcome, DispatchError> {
        Ok(CompactionOutcome::NoOp)
    }

    /// Re-send `agent`'s startup context (identity + TLDR + SUMMARY + the
    /// 4-layer navigation map) on the SAME session after a compaction, so
    /// important memory survives (the critical owner requirement). Default
    /// `Ok(())` no-op: stateless dispatchers, or those whose native mechanism
    /// self-reinjects (reported [`CompactionOutcome::CompactedSelfReinjected`]).
    async fn reinject_startup_context(
        &self,
        _agent: &LoadedAgent,
        _source_role: &str,
    ) -> Result<(), DispatchError> {
        Ok(())
    }

    /// Reset `agent`'s session so the next dispatch starts completely fresh —
    /// the reactive fallback for when [`AgentDispatcher::compact`] itself
    /// overflowed on an already-too-full thread. For codex this drops the
    /// persisted + in-memory thread so the next turn does a fresh
    /// `thread/start` (re-embedding the full startup context). Default no-op:
    /// stateless dispatchers have no session to reset.
    async fn reset_session(&self, _agent: &LoadedAgent) -> Result<(), DispatchError> {
        Ok(())
    }
}

/// Whether a [`DispatchError`] is a context-window overflow (the reactive
/// compaction trigger). codex surfaces it as a `Backend` error whose message
/// carries `contextWindowExceeded`.
pub fn is_overflow_error(err: &DispatchError) -> bool {
    matches!(err, DispatchError::Backend { message, .. } if message.contains("contextWindowExceeded"))
}

#[async_trait]
pub trait DispatchObserver: Send + Sync {
    /// Fired exactly once per dispatch attempt, right before the pipeline
    /// awaits the dispatcher's `dispatch_streaming` / `dispatch_with_effort`.
    /// 🤔 emoji should land here.
    async fn on_dispatch_started(&self, agent: &str);

    async fn on_phase(&self, _phase: PhaseEvent) {}
}

/// Vendor-agnostic in-turn phase event (#86 v1). Each backend translates
/// its own protocol events into one of these variants so the scratchpad
/// updater (or any other observer) can show user-facing status without
/// knowing what model is running underneath.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhaseEvent {
    /// Only a stable event ID. Never copy arguments or results to the card.
    Action(String),
    /// Agent is doing internal reasoning (no visible output yet).
    Reasoning,
    /// Agent has started writing its final reply.
    WritingReply,
    /// Agent is invoking a shell / curl / external command. The string
    /// is a short label (first ~50 chars of the command).
    RunningCommand(String),
    /// Agent is reading a file (path or short label).
    ReadingFile(String),
    /// Agent is writing a file (path or short label).
    WritingFile(String),
    /// Agent is making a web search / fetch (target or short label).
    WebSearch(String),
    /// Generic catch-all when the backend reports a tool call but the
    /// type doesn't fit a more specific variant. String is the tool
    /// name as the backend reported it.
    ToolCall(String),
    /// A previously-running tool finished (idle, ready for next phase).
    Idle,
}

/// Test double — returns a canned response without spawning anything.
pub struct MockDispatcher {
    /// Pre-canned reply text.
    pub reply_text: String,
}

impl MockDispatcher {
    /// Build a mock that always replies with `reply_text`.
    pub fn returning(reply_text: impl Into<String>) -> Self {
        Self {
            reply_text: reply_text.into(),
        }
    }
}

#[async_trait]
impl AgentDispatcher for MockDispatcher {
    async fn dispatch(
        &self,
        _agent: &LoadedAgent,
        _source_role: &str,
        _text: &str,
    ) -> Result<AgentResponse, DispatchError> {
        Ok(AgentResponse {
            text: self.reply_text.clone(),
            actual_model: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::config::BoundarySpec;
    use std::path::PathBuf;

    fn agent() -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle {
                name: "finance".into(),
                repo_path: PathBuf::from("/tmp"),
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    #[tokio::test]
    async fn batch_collection_closes_all_unused_channels_before_collecting_answers() {
        let (answer_tx, answer_rx) = mpsc::channel(1);
        let (comment_tx, comment_rx) = mpsc::channel(1);
        let (phase_tx, phase_rx) = mpsc::channel(1);
        let (reason_tx, reason_rx) = mpsc::channel(1);
        let completion = tokio::spawn(async move {
            // One sequential producer like an SDK event reader. All four
            // queues would overflow if the batch caller neglected any one.
            for _ in 0..128 {
                let _ = comment_tx.send(Ok("progress".into())).await;
                let _ = phase_tx.send(PhaseEvent::Idle).await;
                let _ = reason_tx.send(Ok("thinking".into())).await;
                answer_tx.send(Ok("a".into())).await.unwrap();
            }
            Ok(AgentResponse { text: String::new(), actual_model: Some("model".into()) })
        });
        let handle = StreamingHandle {
            chunks: answer_rx, commentary: Some(comment_rx), phases: Some(phase_rx),
            reasoning: Some(reason_rx), completion,
        };
        let reply = tokio::time::timeout(std::time::Duration::from_secs(1), handle.collect_response("test"))
            .await.expect("batch response stuck behind unused channels").unwrap();
        assert_eq!(reply.text, "a".repeat(128));
        assert_eq!(reply.actual_model.as_deref(), Some("model"));
    }

    #[tokio::test]
    async fn batch_collection_preserves_completion_fallback_and_errors() {
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let handle = StreamingHandle {
            chunks: rx, commentary: None, phases: None, reasoning: None,
            completion: tokio::spawn(async { Ok(AgentResponse::text_only("fallback")) }),
        };
        assert_eq!(handle.collect_response("test").await.unwrap().text, "fallback");

        let (tx, rx) = mpsc::channel(1);
        tx.send(Err(DispatchError::Timeout("test".into()))).await.unwrap();
        drop(tx);
        let handle = StreamingHandle {
            chunks: rx, commentary: None, phases: None, reasoning: None,
            completion: tokio::spawn(async { Err(DispatchError::Timeout("test".into())) }),
        };
        assert!(matches!(handle.collect_response("test").await, Err(DispatchError::Timeout(_))));
    }

    #[tokio::test]
    async fn mock_returns_canned_reply() {
        let m = MockDispatcher::returning("hello back");
        let r = m.dispatch(&agent(), "owner", "hi").await.unwrap();
        assert_eq!(r.text, "hello back");
    }

    #[tokio::test]
    async fn dispatch_ephemeral_default_delegates_to_dispatch() {
        let m = MockDispatcher::returning("cron reply");
        let r = m
            .dispatch_ephemeral(&agent(), "owner", "do the thing", EffortLevel::default())
            .await
            .unwrap();
        assert_eq!(r.text, "cron reply");
    }

    #[test]
    fn fill_ratio_handles_zero_and_normal() {
        // Unknown window (0) never trips the gate → 0.0.
        assert_eq!(ContextStatus { used_tokens: 0, window_tokens: 0 }.fill_ratio(), 0.0);
        assert_eq!(ContextStatus { used_tokens: 999, window_tokens: 0 }.fill_ratio(), 0.0);
        let r = ContextStatus { used_tokens: 80, window_tokens: 100 }.fill_ratio();
        assert!((r - 0.8).abs() < 1e-6, "got {r}");
    }

    #[tokio::test]
    async fn default_compaction_surface_is_all_noop() {
        // A stateless dispatcher keeps every default: no status, never needs
        // compaction, compact is a NoOp, reinject succeeds doing nothing.
        let m = MockDispatcher::returning("x");
        let a = agent();
        assert_eq!(m.context_status(&a), None);
        assert!(!m.needs_compaction(&a, 0.8));
        assert_eq!(m.compact(&a).await.unwrap(), CompactionOutcome::NoOp);
        assert!(m.reinject_startup_context(&a, "owner").await.is_ok());
    }

    /// Dispatcher that reports a fixed fill, to exercise the
    /// `needs_compaction` default's threshold comparison.
    struct StatusMock(ContextStatus);
    #[async_trait::async_trait]
    impl AgentDispatcher for StatusMock {
        async fn dispatch(
            &self,
            _a: &LoadedAgent,
            _r: &str,
            _t: &str,
        ) -> Result<AgentResponse, DispatchError> {
            Ok(AgentResponse { text: String::new(), actual_model: None })
        }
        fn context_status(&self, _a: &LoadedAgent) -> Option<ContextStatus> {
            Some(self.0)
        }
    }

    #[test]
    fn needs_compaction_default_uses_threshold() {
        let a = agent();
        let at80 = StatusMock(ContextStatus { used_tokens: 80, window_tokens: 100 });
        assert!(at80.needs_compaction(&a, 0.80), "0.80 fill ≥ 0.80 threshold");
        assert!(at80.needs_compaction(&a, 0.75), "0.80 fill ≥ 0.75 threshold");
        assert!(!at80.needs_compaction(&a, 0.85), "0.80 fill < 0.85 threshold");
    }

    #[test]
    fn is_overflow_error_matches_context_window_only() {
        let overflow = DispatchError::Backend {
            agent: "agentX".into(),
            message: "server error notification (contextWindowExceeded): ran out of room".into(),
        };
        assert!(is_overflow_error(&overflow));
        let other = DispatchError::Backend {
            agent: "agentX".into(),
            message: "rate limited".into(),
        };
        assert!(!is_overflow_error(&other));
        assert!(!is_overflow_error(&DispatchError::Timeout("agentX".into())));
    }

    // ── StreamingHandle::finish: a silent stream is not a reason ──────────

    fn silent<T>() -> Result<T, DispatchError> {
        // Exactly what the Telegram pump raises for a stream with no chunks.
        Err(DispatchError::NoOutput { agent: "<streaming>".into(), vendor: None })
    }

    fn completing(
        result: Result<AgentResponse, DispatchError>,
    ) -> JoinHandle<Result<AgentResponse, DispatchError>> {
        tokio::spawn(async move { result })
    }

    #[tokio::test]
    async fn a_silent_stream_yields_to_the_completions_specific_error() {
        let cause = DispatchError::Backend { agent: "finance".into(), message: "login expired".into() };
        let got = StreamingHandle::finish::<()>("finance", silent(), completing(Err(cause))).await;
        match got {
            Err(DispatchError::Backend { message, .. }) => assert_eq!(message, "login expired"),
            other => panic!("the specific cause was replaced: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_silent_stream_with_an_answer_delivers_the_answer() {
        let got = StreamingHandle::finish::<Vec<u8>>(
            "finance",
            silent(),
            completing(Ok(AgentResponse::text_only("答案在這裡"))),
        )
        .await;
        let (streamed, response) = got.expect("a turn that answered must not be failed for not streaming");
        assert!(streamed.is_empty(), "nothing was streamed, so nothing may be claimed on screen");
        assert_eq!(response.text, "答案在這裡");
    }

    #[tokio::test]
    async fn a_silent_stream_with_a_blank_answer_says_so_against_the_real_agent() {
        for blank in ["", "  \n"] {
            let got = StreamingHandle::finish::<()>(
                "finance",
                silent(),
                completing(Ok(AgentResponse::text_only(blank))),
            )
            .await;
            match got {
                Err(DispatchError::NoOutput { agent, vendor }) => {
                    assert_eq!(agent, "finance", "the pump's placeholder name must not survive");
                    assert_eq!(vendor, None);
                }
                other => panic!("blank answer {blank:?} was not reported as no output: {other:?}"),
            }
        }
    }

    /// The rule above is only for the silent stream. A stream that carried
    /// its own reason (an overload) still beats the process-exit diagnostic.
    #[tokio::test]
    async fn a_stream_that_carried_a_reason_still_beats_the_completion() {
        let busy = DispatchError::UpstreamBusy {
            agent: "finance".into(),
            vendor: "claude".into(),
            category: "overloaded".into(),
            attempts: 10,
            status: Some(529),
        };
        let exit = DispatchError::Backend { agent: "finance".into(), message: "exited with 1".into() };
        let got = StreamingHandle::finish::<()>("finance", Err(busy), completing(Err(exit))).await;
        assert!(matches!(got, Err(DispatchError::UpstreamBusy { .. })), "{got:?}");
    }

    #[tokio::test]
    async fn an_unconfirmed_stop_still_outranks_a_silent_stream() {
        let stop = DispatchError::StopUnconfirmed { agent: "finance".into(), message: "no ack".into() };
        let got = StreamingHandle::finish::<()>("finance", silent(), completing(Err(stop))).await;
        assert!(matches!(got, Err(DispatchError::StopUnconfirmed { .. })), "{got:?}");
    }

    #[test]
    fn naming_the_vendor_fills_only_a_silent_turn_that_lacks_one() {
        let named = DispatchError::NoOutput { agent: "a".into(), vendor: None }.naming_vendor(Some("codex"));
        assert!(matches!(&named, DispatchError::NoOutput { vendor: Some(v), .. } if v == "codex"), "{named:?}");
        assert!(named.to_string().contains("codex"), "{named}");

        let kept = DispatchError::NoOutput { agent: "a".into(), vendor: Some("claude".into()) }
            .naming_vendor(Some("codex"));
        assert!(matches!(&kept, DispatchError::NoOutput { vendor: Some(v), .. } if v == "claude"), "{kept:?}");

        let other = DispatchError::Timeout("a".into()).naming_vendor(Some("codex"));
        assert!(matches!(other, DispatchError::Timeout(_)));
    }
}
