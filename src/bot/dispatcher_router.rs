//! R29 — per-agent dispatcher router.
//!
//! Wraps a `HashMap<agent_name, Arc<dyn AgentDispatcher>>` behind a
//! single `AgentDispatcher` impl so the pipeline stays oblivious to
//! the "different agents → different models / backends" change.
//!
//! Lookup: the dispatcher trait passes `&LoadedAgent` on every call,
//! so we just key on `agent.handle.name`. Misses fall through to a
//! configurable `fallback` dispatcher (the env-driven one from
//! `build_dispatcher` in main.rs). That keeps legacy configs working:
//! when no agent declares a per-agent dispatcher, every lookup hits
//! the fallback and behaviour is identical to pre-R29.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use tracing::warn;

use crate::agents::LoadedAgent;
use crate::bot::approval::ApprovalGate;
use crate::bot::dispatcher::{
    AgentDispatcher, AgentResponse, DispatchError, StreamingHandle,
};
use crate::bot::effort::EffortLevel;

/// Chunks the relay holds between the producer and the pump.
const RELAY_CAPACITY: usize = 32;

/// How long the version verdict waits for the stream to end after the
/// completion did. The pump normally drains the rest at once; a caller that
/// stopped reading drops the stream, which ends the relay. This only bounds a
/// consumer that neither reads nor drops — then no verdict is given (the
/// version stays on trial for the next turn) rather than a task kept forever.
const RELAY_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Hand `upstream` to the caller as it comes, in order, and report the first
/// error it carried once it ends. Stops when upstream ends or the caller
/// drops its side; the upstream is dropped then, so a producer still sending
/// stops too.
async fn relay_chunks(
    mut upstream: tokio::sync::mpsc::Receiver<Result<String, DispatchError>>,
    downstream: tokio::sync::mpsc::Sender<Result<String, DispatchError>>,
    first_error: tokio::sync::oneshot::Sender<Result<(), DispatchError>>,
) {
    let mut seen = Ok(());
    while let Some(item) = upstream.recv().await {
        if let (Err(e), Ok(())) = (&item, &seen) {
            seen = Err(e.clone());
        }
        if downstream.send(item).await.is_err() {
            break;
        }
    }
    drop(upstream);
    let _ = first_error.send(seen);
}

/// Map-backed dispatcher. `fallback` is consulted whenever an agent
/// is not in the map (so the legacy "single global dispatcher"
/// behaviour is preserved bit-for-bit when nobody opts in).
pub struct DispatcherRouter {
    per_agent: std::sync::RwLock<HashMap<String, Arc<dyn AgentDispatcher>>>,
    fallback: Arc<dyn AgentDispatcher>,
    /// Last gate handed to [`AgentDispatcher::set_approval_gate`]. Hot-
    /// swapped dispatchers are built AFTER boot wiring, so `swap` re-applies
    /// this gate to every incoming dispatcher — without it a swapped-in
    /// codex-app-server would silently lose its approval prompts.
    gate: std::sync::RwLock<Option<Arc<dyn ApprovalGate>>>,
    /// Watches the installed CLI version around every turn
    /// ([`crate::bot::cli_version`]); `None` in tests that do not need it.
    cli_versions: Option<Arc<crate::bot::cli_version::CliVersions>>,
}

impl DispatcherRouter {
    /// Wrap a per-agent map with a fallback for unmapped agents.
    pub fn new(
        per_agent: HashMap<String, Arc<dyn AgentDispatcher>>,
        fallback: Arc<dyn AgentDispatcher>,
    ) -> Self {
        Self {
            per_agent: std::sync::RwLock::new(per_agent),
            fallback,
            gate: std::sync::RwLock::new(None),
            cli_versions: None,
        }
    }

    /// Have every turn read the CLI version before it runs and report how it
    /// ended (see [`crate::bot::cli_version`]).
    pub fn with_cli_versions(mut self, versions: Arc<crate::bot::cli_version::CliVersions>) -> Self {
        self.cli_versions = Some(versions);
        self
    }

    /// Before a turn: the version ticket for the vendor behind `agent`.
    async fn begin_turn(
        &self,
        dispatcher: &dyn AgentDispatcher,
        agent: &str,
    ) -> Option<crate::bot::cli_version::Ticket> {
        let versions = self.cli_versions.as_ref()?;
        // What to read is what this dispatcher starts, its own answer.
        let run = dispatcher.cli_run_for(agent)?;
        Some(versions.begin(&run).await)
    }

    /// After a turn that ended with `result`.
    fn end_turn<T>(&self, ticket: Option<crate::bot::cli_version::Ticket>, result: &Result<T, DispatchError>) {
        if let (Some(versions), Some(ticket)) = (&self.cli_versions, ticket) {
            versions.finish(&ticket, result.as_ref().map(|_| ()));
        }
    }

    /// Resolve the dispatcher for `agent`. Public so the daemon can
    /// look up per-agent model labels for the reply tag (R22 emoji /
    /// reply-tag uses `dispatcher.model_label()` and that string
    /// should reflect the *agent's* model, not the fallback's).
    pub fn for_agent(&self, agent: &str) -> Arc<dyn AgentDispatcher> {
        self.per_agent
            .read()
            .expect("dispatcher map lock poisoned")
            .get(agent)
            .cloned()
            .unwrap_or_else(|| self.fallback.clone())
    }

    /// Returns true when `agent` has an explicit per-agent dispatcher.
    pub fn has_explicit(&self, agent: &str) -> bool {
        self.per_agent
            .read()
            .expect("dispatcher map lock poisoned")
            .contains_key(agent)
    }

    /// Iterator over every distinct dispatcher (per-agent + fallback,
    /// de-duplicated by Arc identity). Used by the boot path to
    /// broadcast `set_approval_gate` to all of them.
    pub fn all_distinct(&self) -> Vec<Arc<dyn AgentDispatcher>> {
        let mut seen: Vec<Arc<dyn AgentDispatcher>> = Vec::new();
        let mut push = |d: Arc<dyn AgentDispatcher>| {
            if !seen.iter().any(|x| Arc::ptr_eq(x, &d)) {
                seen.push(d);
            }
        };
        for d in self
            .per_agent
            .read()
            .expect("dispatcher map lock poisoned")
            .values()
        {
            push(d.clone());
        }
        push(self.fallback.clone());
        seen
    }

    pub async fn swap(&self, agent: &str, dispatcher: Arc<dyn AgentDispatcher>) {
        let gate = self.gate.read().expect("gate lock poisoned").clone();
        if let Some(gate) = gate {
            dispatcher.set_approval_gate(gate).await;
        }
        self.per_agent
            .write()
            .expect("dispatcher map lock poisoned")
            .insert(agent.to_string(), dispatcher);
        // The session the new dispatcher talks to may be an older one than
        // the record knows about: give it the full rules again next turn.
        crate::bot::rules_sync::forget(agent);
    }

    /// Drop `agent`'s per-agent dispatcher so it falls back to the shared
    /// fallback (= "清除 override" for an agent whose config.yaml carries no
    /// dispatcher of its own). No-op if not mapped.
    pub fn remove(&self, agent: &str) {
        self.per_agent
            .write()
            .expect("dispatcher map lock poisoned")
            .remove(agent);
        crate::bot::rules_sync::forget(agent);
    }
}

#[async_trait]
impl AgentDispatcher for DispatcherRouter {
    async fn dispatch(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
    ) -> Result<AgentResponse, DispatchError> {
        let d = self.for_agent(&agent.handle.name);
        let ticket = self.begin_turn(&*d, &agent.handle.name).await;
        let result = d.dispatch(agent, source_role, text).await;
        self.end_turn(ticket, &result);
        result
    }

    async fn dispatch_with_effort(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
    ) -> Result<AgentResponse, DispatchError> {
        let d = self.for_agent(&agent.handle.name);
        let ticket = self.begin_turn(&*d, &agent.handle.name).await;
        let result = d.dispatch_with_effort(agent, source_role, text, effort).await;
        self.end_turn(ticket, &result);
        result
    }

    async fn dispatch_ephemeral(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
    ) -> Result<AgentResponse, DispatchError> {
        let d = self.for_agent(&agent.handle.name);
        let ticket = self.begin_turn(&*d, &agent.handle.name).await;
        let result = d.dispatch_ephemeral(agent, source_role, text, effort).await;
        self.end_turn(ticket, &result);
        result
    }

    async fn dispatch_streaming(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
    ) -> Result<StreamingHandle, DispatchError> {
        let d = self.for_agent(&agent.handle.name);
        let ticket = self.begin_turn(&*d, &agent.handle.name).await;
        let mut handle = match d.dispatch_streaming(agent, source_role, text, effort).await {
            Ok(handle) => handle,
            Err(e) => {
                self.end_turn::<()>(ticket, &Err(e.clone()));
                return Err(e);
            }
        };
        // The turn ends when the completion does, not when the stream opens,
        // and it ends the way the user sees it: the stream's own error (a busy
        // vendor named in a chunk) outranks the completion's generic exit.
        if let (Some(versions), Some(ticket)) = (self.cli_versions.clone(), ticket) {
            let (relay_tx, relay_rx) = tokio::sync::mpsc::channel(RELAY_CAPACITY);
            let upstream = std::mem::replace(&mut handle.chunks, relay_rx);
            let (streamed_tx, streamed_rx) = tokio::sync::oneshot::channel();
            tokio::spawn(relay_chunks(upstream, relay_tx, streamed_tx));

            let inner = handle.completion;
            let name = agent.handle.name.clone();
            let (result_tx, result_rx) = tokio::sync::oneshot::channel();
            // The caller gets the completion at once; the verdict is a
            // separate task, so the turn never waits for it.
            handle.completion = tokio::spawn(async move {
                let result = match inner.await {
                    Ok(result) => result,
                    Err(e) => Err(DispatchError::Backend {
                        agent: name,
                        message: format!("completion join: {e}"),
                    }),
                };
                let _ = result_tx.send(result.clone());
                result
            });
            let name = agent.handle.name.clone();
            tokio::spawn(async move {
                let Ok(completion) = result_rx.await else { return };
                match tokio::time::timeout(RELAY_WAIT, streamed_rx).await {
                    Ok(Ok(streamed)) => {
                        let judged = crate::bot::dispatcher::combine_outcome(&name, streamed, completion);
                        versions.finish(&ticket, judged.as_ref().map(|_| ()));
                    }
                    _ => warn!(agent = %name, "the stream did not end in time: no verdict on the CLI version"),
                }
            });
        }
        Ok(handle)
    }

    fn model_label(&self) -> String {
        // R29 caveat: the trait's `model_label` doesn't know which
        // agent is being dispatched, so router-level callers have no
        // way to pick the right per-agent label here. The reply tag
        // path uses [`Self::model_label_for`] (which IS agent-aware)
        // so the fallback below only fires for unrelated callers.
        self.fallback.model_label()
    }

    fn model_label_for(&self, agent: &str) -> String {
        self.for_agent(agent).model_label()
    }

    fn quota_vendor_for(&self, agent: &str) -> Option<crate::bot::vendor::Vendor> {
        self.for_agent(agent).quota_vendor_for(agent)
    }

    /// Asked of the agent's own dispatcher, like the quota vendor: one kage
    /// runs several vendors side by side.
    fn cli_run_for(&self, agent: &str) -> Option<crate::bot::dispatcher::CliRun> {
        self.for_agent(agent).cli_run_for(agent)
    }

    /// Fan out to every distinct dispatcher: quota is an account-level fact,
    /// not a per-agent one, and the pipeline calls this on whichever agent
    /// happened to finish a turn.
    async fn refresh_quota(&self) {
        for d in self.all_distinct() {
            d.refresh_quota().await;
        }
    }

    /// Refresh every distinct provider after the machine-wide CLI updater.
    /// Do not short-circuit after the first success: one kage installation
    /// may have more than one pull-based vendor behind the router.
    async fn refresh_models(&self) -> bool {
        let mut refreshed = false;
        for d in self.all_distinct() {
            if d.refresh_models().await {
                refreshed = true;
            }
        }
        refreshed
    }

    fn effort_name(&self, effort: EffortLevel) -> String {
        self.fallback.effort_name(effort)
    }

    /// Same per-agent routing as `model_label_for`: the `/effort` picker
    /// prints this next to each L-level, and L5 is `max` for a claude agent
    /// but `xhigh` for a codex one. Asking `fallback` would label every
    /// agent with whichever vendor happens to be default.
    fn effort_name_for(&self, agent: &str, effort: EffortLevel) -> String {
        self.for_agent(agent).effort_name(effort)
    }

    async fn set_approval_gate(&self, gate: Arc<dyn ApprovalGate>) {
        // Remember the gate so dispatchers hot-swapped in later inherit it
        // (see [`Self::swap`]), then fan out to every distinct dispatcher so
        // codex-app-server gets its gate even when it's behind the router.
        *self.gate.write().expect("gate lock poisoned") = Some(gate.clone());
        for d in self.all_distinct() {
            d.set_approval_gate(gate.clone()).await;
        }
    }

    fn session_state_for(&self, agent: &LoadedAgent) -> crate::bot::dispatcher::SessionState {
        self.for_agent(&agent.handle.name).session_state_for(agent)
    }

    fn context_status(
        &self,
        agent: &LoadedAgent,
    ) -> Option<crate::bot::dispatcher::ContextStatus> {
        self.for_agent(&agent.handle.name).context_status(agent)
    }

    fn needs_compaction(&self, agent: &LoadedAgent, threshold: f32) -> bool {
        self.for_agent(&agent.handle.name)
            .needs_compaction(agent, threshold)
    }

    async fn compact(
        &self,
        agent: &LoadedAgent,
    ) -> Result<crate::bot::dispatcher::CompactionOutcome, DispatchError> {
        self.for_agent(&agent.handle.name).compact(agent).await
    }

    async fn reinject_startup_context(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
    ) -> Result<(), DispatchError> {
        self.for_agent(&agent.handle.name)
            .reinject_startup_context(agent, source_role)
            .await
    }

    async fn reset_session(&self, agent: &LoadedAgent) -> Result<(), DispatchError> {
        self.for_agent(&agent.handle.name).reset_session(agent).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::dispatcher::MockDispatcher;

    fn agent(name: &str) -> LoadedAgent {
        use crate::agents::AgentHandle;
        use crate::config::{AgentRouting, BoundarySpec};
        use std::path::PathBuf;
        LoadedAgent {
            handle: AgentHandle {
                name: name.into(),
                repo_path: PathBuf::from("/tmp"),
            },
            boundary: BoundarySpec {
                allowed_roles: vec!["owner".into()],
                cannot_share_with: vec![],
                allowed_skills: None,
            },
            persistent_session: false,
            routing: AgentRouting::default(),
            thread_id: 0,
        }
    }

    #[tokio::test]
    async fn falls_back_when_agent_not_mapped() {
        let fallback = Arc::new(MockDispatcher::returning("fallback"));
        let router = DispatcherRouter::new(HashMap::new(), fallback);
        let r = router
            .dispatch(&agent("unknown"), "owner", "hi")
            .await
            .unwrap();
        assert_eq!(r.text, "fallback");
    }

    #[tokio::test]
    async fn uses_mapped_dispatcher_for_known_agent() {
        let fallback: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("fallback"));
        let specific: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("specific"));
        let mut map = HashMap::new();
        map.insert("finance".to_string(), specific);
        let router = DispatcherRouter::new(map, fallback);

        let r = router
            .dispatch(&agent("finance"), "owner", "hi")
            .await
            .unwrap();
        assert_eq!(r.text, "specific");
    }

    #[test]
    fn all_distinct_dedups_arc_identity() {
        let fallback: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("x"));
        let mut map = HashMap::new();
        // Same Arc inserted under two names.
        map.insert("a".to_string(), fallback.clone());
        map.insert("b".to_string(), fallback.clone());
        let router = DispatcherRouter::new(map, fallback);
        assert_eq!(router.all_distinct().len(), 1);
    }

    #[test]
    fn all_distinct_keeps_separate_arcs() {
        let fallback: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("a"));
        let other: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("b"));
        let mut map = HashMap::new();
        map.insert("x".to_string(), other);
        let router = DispatcherRouter::new(map, fallback);
        assert_eq!(router.all_distinct().len(), 2);
    }

    #[test]
    fn has_explicit_only_for_mapped_agents() {
        let fallback: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("x"));
        let mut map = HashMap::new();
        let specific: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("y"));
        map.insert("supervisor".to_string(), specific);
        let router = DispatcherRouter::new(map, fallback);
        assert!(router.has_explicit("supervisor"));
        assert!(!router.has_explicit("finance"));
    }

    struct TierMock(&'static str);

    #[async_trait]
    impl AgentDispatcher for TierMock {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            Ok(AgentResponse::text_only(self.0))
        }

        fn effort_name(&self, _effort: EffortLevel) -> String {
            self.0.to_string()
        }
    }

    #[test]
    fn effort_name_for_asks_the_agents_own_dispatcher_not_the_fallback() {
        let fallback: Arc<dyn AgentDispatcher> = Arc::new(TierMock("max"));
        let codex_like: Arc<dyn AgentDispatcher> = Arc::new(TierMock("xhigh"));
        let mut map = HashMap::new();
        map.insert("旅遊".to_string(), codex_like);
        let router = DispatcherRouter::new(map, fallback);

        assert_eq!(
            router.effort_name_for("旅遊", EffortLevel::L5),
            "xhigh",
            "a mapped agent must report its own vendor's tier name"
        );
        assert_eq!(
            router.effort_name_for("unknown", EffortLevel::L5),
            "max",
            "an unmapped agent falls back, exactly like dispatch does"
        );
    }

    struct ModelRefreshMock {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        refreshed: bool,
    }

    #[async_trait]
    impl AgentDispatcher for ModelRefreshMock {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            Ok(AgentResponse::text_only("unused"))
        }

        async fn refresh_models(&self) -> bool {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.refreshed
        }
    }

    #[tokio::test]
    async fn model_refresh_reaches_every_distinct_dispatcher() {
        let fallback_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mapped_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fallback: Arc<dyn AgentDispatcher> = Arc::new(ModelRefreshMock {
            calls: fallback_calls.clone(),
            refreshed: false,
        });
        let mapped: Arc<dyn AgentDispatcher> = Arc::new(ModelRefreshMock {
            calls: mapped_calls.clone(),
            refreshed: true,
        });
        let mut map = HashMap::new();
        map.insert("總管".to_string(), mapped);
        let router = DispatcherRouter::new(map, fallback);

        assert!(router.refresh_models().await);
        assert_eq!(
            fallback_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            mapped_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    /// Distinguishes ephemeral from normal dispatch so the forwarding test
    /// can prove the router reaches the per-agent `dispatch_ephemeral`
    /// override instead of degrading to `dispatch_with_effort` (the
    /// v0.0.8–v0.0.16 session-pollution regression).
    struct EphemeralAwareMock;

    #[async_trait]
    impl AgentDispatcher for EphemeralAwareMock {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            Ok(AgentResponse::text_only("normal-turn"))
        }

        async fn dispatch_ephemeral(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
            _effort: EffortLevel,
        ) -> Result<AgentResponse, DispatchError> {
            Ok(AgentResponse::text_only("ephemeral-turn"))
        }
    }

    #[tokio::test]
    async fn swap_replaces_dispatcher_on_next_dispatch_without_restart() {
        let fallback: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("fallback"));
        let old: Arc<dyn AgentDispatcher> = Arc::new(MockDispatcher::returning("old-model"));
        let mut map = HashMap::new();
        map.insert("finance".to_string(), old);
        let router = DispatcherRouter::new(map, fallback);
        let r = router.dispatch(&agent("finance"), "owner", "hi").await.unwrap();
        assert_eq!(r.text, "old-model");

        let new: Arc<dyn AgentDispatcher> = Arc::new(MockDispatcher::returning("new-model"));
        router.swap("finance", new).await;
        let r = router.dispatch(&agent("finance"), "owner", "hi").await.unwrap();
        assert_eq!(
            r.text, "new-model",
            "swap must take effect on the very next dispatch — no restart"
        );
    }

    #[tokio::test]
    async fn remove_falls_back_to_shared_dispatcher() {
        let fallback: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("fallback"));
        let specific: Arc<dyn AgentDispatcher> = Arc::new(MockDispatcher::returning("specific"));
        let mut map = HashMap::new();
        map.insert("finance".to_string(), specific);
        let router = DispatcherRouter::new(map, fallback);
        assert!(router.has_explicit("finance"));

        router.remove("finance");
        assert!(!router.has_explicit("finance"));
        let r = router.dispatch(&agent("finance"), "owner", "hi").await.unwrap();
        assert_eq!(r.text, "fallback");
    }

    /// Records whether `set_approval_gate` reached this dispatcher.
    struct GateRecorder(std::sync::atomic::AtomicBool);

    #[async_trait]
    impl AgentDispatcher for GateRecorder {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            Ok(AgentResponse::text_only("gated"))
        }

        async fn set_approval_gate(&self, _gate: Arc<dyn ApprovalGate>) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Minimal gate — swap-inheritance test only cares that SOME gate
    /// object is forwarded, not what it decides.
    struct AllowAllGate;

    #[async_trait]
    impl ApprovalGate for AllowAllGate {
        async fn check_and_approve(
            &self,
            _req: crate::permissions::ToolRequest,
        ) -> crate::permissions::Decision {
            crate::permissions::Decision::AllowOnce
        }
        async fn has_denials(&self, _agent: &str, _vendor: &str) -> bool { false }
    }

    #[tokio::test]
    async fn swap_applies_previously_set_gate_to_incoming_dispatcher() {
        let fallback: Arc<dyn AgentDispatcher> = Arc::new(MockDispatcher::returning("f"));
        let router = DispatcherRouter::new(HashMap::new(), fallback);
        router
            .set_approval_gate(Arc::new(AllowAllGate) as Arc<dyn ApprovalGate>)
            .await;

        let rec = Arc::new(GateRecorder(std::sync::atomic::AtomicBool::new(false)));
        router.swap("finance", rec.clone() as Arc<dyn AgentDispatcher>).await;
        assert!(
            rec.0.load(std::sync::atomic::Ordering::SeqCst),
            "hot-swapped dispatcher must inherit the approval gate set at boot"
        );
    }

    #[tokio::test]
    async fn dispatch_ephemeral_reaches_per_agent_override_not_normal_turn() {
        let fallback: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("fallback"));
        let specific: Arc<dyn AgentDispatcher> = Arc::new(EphemeralAwareMock);
        let mut map = HashMap::new();
        map.insert("finance".to_string(), specific);
        let router = DispatcherRouter::new(map, fallback);

        let r = router
            .dispatch_ephemeral(&agent("finance"), "owner", "cron prompt", EffortLevel::default())
            .await
            .unwrap();
        assert_eq!(
            r.text, "ephemeral-turn",
            "router must forward to the per-agent dispatch_ephemeral, not degrade to a normal turn"
        );
    }

    // ---- CLI version watch ------------------------------------------------

    /// A dispatcher whose CLI is claude's and whose turns fail on demand —
    /// in the call itself, or (streaming) only when the stream completes.
    struct Flaky {
        fail: bool,
        run: Option<crate::bot::dispatcher::CliRun>,
    }

    /// The run of a Claude dispatcher whose program is the home link.
    fn claude_run_in(home: &std::path::Path) -> crate::bot::dispatcher::CliRun {
        crate::bot::dispatcher::CliRun {
            vendor: crate::bot::vendor::Vendor::Claude,
            program: home.join(".local/bin/claude"),
            runs_installed: Some(true),
        }
    }

    #[async_trait]
    impl AgentDispatcher for Flaky {
        async fn dispatch(&self, _a: &LoadedAgent, _r: &str, _t: &str) -> Result<AgentResponse, DispatchError> {
            if self.fail {
                Err(DispatchError::Backend { agent: "a".into(), message: "process exited 1".into() })
            } else {
                Ok(AgentResponse::text_only("ok"))
            }
        }
        async fn dispatch_streaming(
            &self,
            _a: &LoadedAgent,
            _r: &str,
            _t: &str,
            _e: EffortLevel,
        ) -> Result<StreamingHandle, DispatchError> {
            let (tx, rx) = tokio::sync::mpsc::channel(2);
            let fail = self.fail;
            let completion = tokio::spawn(async move {
                drop(tx);
                if fail {
                    Err(DispatchError::Backend { agent: "a".into(), message: "died after start".into() })
                } else {
                    Ok(AgentResponse::text_only("ok"))
                }
            });
            Ok(StreamingHandle { chunks: rx, commentary: None, phases: None, reasoning: None, completion })
        }
        fn cli_run_for(&self, _agent: &str) -> Option<crate::bot::dispatcher::CliRun> {
            self.run.clone()
        }
    }

    fn claude_home(current: &str) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".local/share/claude/versions");
        std::fs::create_dir_all(&dir).unwrap();
        for v in ["2.1.331", "2.1.332"] {
            std::fs::write(dir.join(v), "bin").unwrap();
        }
        std::fs::create_dir_all(home.path().join(".local/bin")).unwrap();
        std::os::unix::fs::symlink(dir.join(current), home.path().join(".local/bin/claude")).unwrap();
        home
    }

    fn claude_link(home: &std::path::Path) -> String {
        std::fs::read_link(home.join(".local/bin/claude"))
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string()
    }

    fn move_claude_to(home: &std::path::Path, version: &str) {
        let link = home.join(".local/bin/claude");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(home.join(".local/share/claude/versions").join(version), link).unwrap();
    }

    /// The first turn after a version change that fails sends the CLI back —
    /// through every way a turn is dispatched, streaming included (which ends
    /// when the completion does, not when the stream opens).
    #[tokio::test]
    async fn every_kind_of_turn_is_watched_for_a_failing_new_version() {
        for way in ["dispatch", "with_effort", "ephemeral", "streaming-open", "streaming-completion"] {
            let home = claude_home("2.1.331");
            let data = tempfile::tempdir().unwrap();
            let versions = Arc::new(crate::bot::cli_version::CliVersions::new(
                data.path().to_path_buf(),
                home.path().to_path_buf(),
            ));
            let notices = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let sink = notices.clone();
            versions.set_notifier(Arc::new(move |t| sink.lock().unwrap().push(t)));
            let good: Arc<dyn AgentDispatcher> = Arc::new(Flaky { fail: false, run: Some(claude_run_in(home.path())) });
            let bad: Arc<dyn AgentDispatcher> = Arc::new(Flaky { fail: true, run: Some(claude_run_in(home.path())) });
            // Streaming "open" failure needs a dispatcher that fails to open.
            let router_good = DispatcherRouter::new(HashMap::new(), good).with_cli_versions(versions.clone());
            router_good.dispatch(&agent("x"), "owner", "hi").await.unwrap();
            move_claude_to(home.path(), "2.1.332");
            let router = DispatcherRouter::new(HashMap::new(), bad).with_cli_versions(versions.clone());
            let a = agent("x");

            match way {
                "dispatch" => assert!(router.dispatch(&a, "owner", "hi").await.is_err()),
                "with_effort" => assert!(router.dispatch_with_effort(&a, "owner", "hi", EffortLevel::default()).await.is_err()),
                "ephemeral" => assert!(router.dispatch_ephemeral(&a, "owner", "hi", EffortLevel::default()).await.is_err()),
                "streaming-open" => {
                    // A dispatcher whose stream cannot even open: the default
                    // streaming goes through `dispatch`, which fails.
                    struct NoOpen(crate::bot::dispatcher::CliRun);
                    #[async_trait]
                    impl AgentDispatcher for NoOpen {
                        async fn dispatch(&self, _a: &LoadedAgent, _r: &str, _t: &str) -> Result<AgentResponse, DispatchError> {
                            Err(DispatchError::Backend { agent: "a".into(), message: "cannot start".into() })
                        }
                        fn cli_run_for(&self, _agent: &str) -> Option<crate::bot::dispatcher::CliRun> {
                            Some(self.0.clone())
                        }
                    }
                    let router = DispatcherRouter::new(HashMap::new(), Arc::new(NoOpen(claude_run_in(home.path())))).with_cli_versions(versions.clone());
                    assert!(router.dispatch_streaming(&a, "owner", "hi", EffortLevel::default()).await.is_err());
                }
                _ => {
                    let handle = router.dispatch_streaming(&a, "owner", "hi", EffortLevel::default()).await.unwrap();
                    assert_eq!(claude_link(home.path()), "2.1.332", "the stream opening is not the end of the turn");
                    assert!(handle.completion.await.unwrap().is_err());
                    // The verdict is given off the turn's path.
                    wait_settled(&versions, 2).await;
                }
            }

            assert_eq!(claude_link(home.path()), "2.1.331", "{way}: the CLI went back");
            assert_eq!(notices.lock().unwrap().len(), 1, "{way}");
        }
    }

    /// A turn that went well on the new version leaves it alone, and an agent
    /// whose dispatcher names no vendor is not watched at all.
    #[tokio::test]
    async fn a_good_turn_keeps_the_new_version_and_an_unnamed_vendor_is_not_watched() {
        let home = claude_home("2.1.331");
        let data = tempfile::tempdir().unwrap();
        let versions = Arc::new(crate::bot::cli_version::CliVersions::new(data.path().to_path_buf(), home.path().to_path_buf()));
        let good: Arc<dyn AgentDispatcher> = Arc::new(Flaky { fail: false, run: Some(claude_run_in(home.path())) });
        let router = DispatcherRouter::new(HashMap::new(), good).with_cli_versions(versions.clone());
        router.dispatch(&agent("x"), "owner", "hi").await.unwrap();
        move_claude_to(home.path(), "2.1.332");
        router.dispatch(&agent("x"), "owner", "hi").await.unwrap();
        assert_eq!(claude_link(home.path()), "2.1.332");

        let silent: Arc<dyn AgentDispatcher> = Arc::new(Flaky { fail: true, run: None });
        let router = DispatcherRouter::new(HashMap::new(), silent).with_cli_versions(versions);
        assert!(router.dispatch(&agent("x"), "owner", "hi").await.is_err());
        assert!(!data.path().join(crate::bot::cli_version::LOG_FILE).exists() || {
            let log = std::fs::read_to_string(data.path().join(crate::bot::cli_version::LOG_FILE)).unwrap();
            !log.contains("rollback")
        });
    }

    #[test]
    fn the_router_asks_the_agents_own_dispatcher_which_cli_it_runs() {
        let gemini = crate::bot::dispatcher::CliRun {
            vendor: crate::bot::vendor::Vendor::Gemini,
            program: "node".into(),
            runs_installed: None,
        };
        let fallback: Arc<dyn AgentDispatcher> = Arc::new(Flaky { fail: false, run: None });
        let specific: Arc<dyn AgentDispatcher> = Arc::new(Flaky { fail: false, run: Some(gemini.clone()) });
        let mut map = HashMap::new();
        map.insert("finance".to_string(), specific);
        let router = DispatcherRouter::new(map, fallback);
        assert_eq!(router.cli_run_for("finance"), Some(gemini));
        assert_eq!(router.cli_run_for("other"), None);
    }

    async fn wait_settled(versions: &crate::bot::cli_version::CliVersions, count: u64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while versions.settled_count() < count && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(versions.settled_count() >= count, "the verdict was never given");
    }

    /// A vendor that is busy: the stream carries `UpstreamBusy`, then the
    /// process exits non-zero. Not-streamed turns just fail.
    struct BusyThenExit(crate::bot::dispatcher::CliRun);

    #[async_trait]
    impl AgentDispatcher for BusyThenExit {
        async fn dispatch(&self, _a: &LoadedAgent, _r: &str, _t: &str) -> Result<AgentResponse, DispatchError> {
            Err(DispatchError::Backend { agent: "a".into(), message: "process exited 1".into() })
        }
        async fn dispatch_streaming(
            &self,
            _a: &LoadedAgent,
            _r: &str,
            _t: &str,
            _e: EffortLevel,
        ) -> Result<StreamingHandle, DispatchError> {
            let (tx, rx) = tokio::sync::mpsc::channel(2);
            tx.try_send(Err(DispatchError::UpstreamBusy {
                agent: "a".into(),
                vendor: "claude".into(),
                category: "overloaded".into(),
                attempts: 3,
                status: Some(529),
            }))
            .unwrap();
            drop(tx);
            let completion = tokio::spawn(async {
                Err(DispatchError::Backend { agent: "a".into(), message: "process exited 1".into() })
            });
            Ok(StreamingHandle { chunks: rx, commentary: None, phases: None, reasoning: None, completion })
        }
        fn cli_run_for(&self, _agent: &str) -> Option<crate::bot::dispatcher::CliRun> {
            Some(self.0.clone())
        }
    }

    /// The stream says the vendor was busy and the process then exits 1: the
    /// user sees "busy", so the turn is not a verdict on the new version. Only
    /// a later turn that fails by itself is.
    #[tokio::test]
    async fn a_busy_vendor_named_in_the_stream_is_not_the_new_versions_fault() {
        let home = claude_home("2.1.331");
        let data = tempfile::tempdir().unwrap();
        let versions = Arc::new(crate::bot::cli_version::CliVersions::new(data.path().to_path_buf(), home.path().to_path_buf()));
        let notices = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = notices.clone();
        versions.set_notifier(Arc::new(move |t| sink.lock().unwrap().push(t)));
        let good: Arc<dyn AgentDispatcher> = Arc::new(Flaky { fail: false, run: Some(claude_run_in(home.path())) });
        DispatcherRouter::new(HashMap::new(), good)
            .with_cli_versions(versions.clone())
            .dispatch(&agent("x"), "owner", "hi")
            .await
            .unwrap();
        move_claude_to(home.path(), "2.1.332");
        let router = DispatcherRouter::new(HashMap::new(), Arc::new(BusyThenExit(claude_run_in(home.path())))).with_cli_versions(versions.clone());
        let a = agent("x");

        let handle = router.dispatch_streaming(&a, "owner", "hi", EffortLevel::default()).await.unwrap();
        let got = handle.collect_response("x").await;
        assert!(matches!(got, Err(DispatchError::UpstreamBusy { .. })), "{got:?}");
        wait_settled(&versions, 2).await;
        assert_eq!(claude_link(home.path()), "2.1.332", "a busy vendor is not a verdict");
        assert!(notices.lock().unwrap().is_empty());

        assert!(router.dispatch(&a, "owner", "hi").await.is_err());
        assert_eq!(claude_link(home.path()), "2.1.331", "the version was still on trial, and this failure decided");
        assert_eq!(notices.lock().unwrap().len(), 1);
    }

    /// A producer that sends until it is told to stop.
    struct Endless {
        stopped: Arc<std::sync::atomic::AtomicBool>,
        run: crate::bot::dispatcher::CliRun,
    }

    #[async_trait]
    impl AgentDispatcher for Endless {
        async fn dispatch(&self, _a: &LoadedAgent, _r: &str, _t: &str) -> Result<AgentResponse, DispatchError> {
            Ok(AgentResponse::text_only("ok"))
        }
        async fn dispatch_streaming(
            &self,
            _a: &LoadedAgent,
            _r: &str,
            _t: &str,
            _e: EffortLevel,
        ) -> Result<StreamingHandle, DispatchError> {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let stopped = self.stopped.clone();
            tokio::spawn(async move {
                for i in 0u32.. {
                    if tx.send(Ok(i.to_string())).await.is_err() {
                        stopped.store(true, std::sync::atomic::Ordering::SeqCst);
                        break;
                    }
                }
            });
            let completion = tokio::spawn(async { Ok(AgentResponse::text_only("done")) });
            Ok(StreamingHandle { chunks: rx, commentary: None, phases: None, reasoning: None, completion })
        }
        fn cli_run_for(&self, _agent: &str) -> Option<crate::bot::dispatcher::CliRun> {
            Some(self.run.clone())
        }
    }

    /// The relay between the producer and the pump keeps the order, and when
    /// the pump stops reading the producer's `send` fails instead of blocking.
    #[tokio::test]
    async fn the_watched_stream_keeps_its_order_and_lets_the_producer_stop() {
        let home = claude_home("2.1.331");
        let data = tempfile::tempdir().unwrap();
        let versions = Arc::new(crate::bot::cli_version::CliVersions::new(data.path().to_path_buf(), home.path().to_path_buf()));
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d: Arc<dyn AgentDispatcher> = Arc::new(Endless { stopped: stopped.clone(), run: claude_run_in(home.path()) });
        let router = DispatcherRouter::new(HashMap::new(), d).with_cli_versions(versions);

        let mut handle = router.dispatch_streaming(&agent("x"), "owner", "hi", EffortLevel::default()).await.unwrap();
        for want in 0..20u32 {
            let got = handle.chunks.recv().await.expect("a chunk").expect("not an error");
            assert_eq!(got, want.to_string(), "chunks arrive in the order they were sent");
        }
        assert!(!stopped.load(std::sync::atomic::Ordering::SeqCst));
        drop(handle.chunks);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stopped.load(std::sync::atomic::Ordering::SeqCst) && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(stopped.load(std::sync::atomic::Ordering::SeqCst), "the producer's send failed once the reader was gone");
    }

    /// A call is code, not a string or a comment: on its line nothing quoted
    /// comes before it.
    fn has_call(src: &str, needle: &str) -> bool {
        src.lines().any(|l| {
            let code = l.trim_start();
            !code.starts_with("//") && l.find(needle).is_some_and(|at| !l[..at].contains('"'))
        })
    }

    fn production_source() -> String {
        let src = include_str!("dispatcher_router.rs");
        src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap()].to_string()
    }

    /// Call-site guards: the router's streaming path judges with the shared
    /// outcome function (the pipeline's own), and what it begins a ticket
    /// with is what the dispatcher says it runs.
    #[test]
    fn the_router_judges_a_stream_like_the_pipeline_and_begins_with_the_dispatchers_run() {
        let prod = production_source();
        assert!(has_call(&prod, &["dispatcher::combine_", "outcome("].concat()), "串流判定要用共用的 combine_outcome");
        let dispatcher = include_str!("dispatcher.rs");
        let dispatcher = &dispatcher[..dispatcher.find(&["#[cfg", "(test)]"].concat()).unwrap()];
        assert!(has_call(dispatcher, &["combine_", "outcome(agent"].concat()), "StreamingHandle::finish 要用同一個函式");
        let begin = &prod[prod.find("async fn begin_turn(").unwrap()..];
        let begin = &begin[..begin.find("\n    }\n").unwrap()];
        assert!(has_call(begin, &["dispatcher.cli_run", "_for(agent)"].concat()), "要問派工的 dispatcher 它跑的是什麼");
        assert!(has_call(begin, &["versions.begin(&", "run)"].concat()), "要把 dispatcher 給的 run 交給 begin");
        // The self-test: a string that spells the call is not the call.
        assert!(!has_call("    tracing::info!(\"dispatcher::combine_outcome(\");", "dispatcher::combine_outcome("));
    }

    /// Call-site guard: each of the four ways to dispatch has to take a
    /// ticket before the turn and settle it after — the watch is only as
    /// good as the one method that skips it.
    #[test]
    fn each_dispatch_method_takes_and_settles_a_version_ticket() {
        let src = include_str!("dispatcher_router.rs");
        let prod = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap()];
        let prod: String = prod.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        // Only the trait impl, not the helpers above it.
        let imp = &prod[prod.find("impl AgentDispatcher for DispatcherRouter").unwrap()..];
        for name in ["dispatch", "dispatch_with_effort", "dispatch_ephemeral", "dispatch_streaming"] {
            let at = imp.find(&format!("async fn {name}(")).unwrap_or_else(|| panic!("{name}"));
            let rest = &imp[at + 10..];
            let end = rest.find("\n    fn ").into_iter().chain(rest.find("\n    async fn ")).min().unwrap_or(rest.len());
            let body = &rest[..end];
            assert!(body.contains(&["self.begin_", "turn("].concat()), "{name} 沒有在回合前領版本票：{body}");
            assert!(
                body.contains(&["self.end_", "turn("].concat()) || body.contains(&["versions.", "finish("].concat()),
                "{name} 沒有在回合後結票：{body}"
            );
            assert!(body.find(&["begin_", "turn("].concat()) < body.find(&format!(".{name}(")), "{name}：領票要在派工之前");
        }
        assert!(
            imp.contains(&["self.for_agent(agent).cli_run", "_for(agent)"].concat()),
            "要問 agent 自己的 dispatcher 是哪一家，不是 fallback"
        );
    }
}
