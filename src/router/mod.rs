//! Message router — thread-id / supervisor / keyword / classifier + boundary.
//!
//! Routes inbound Telegram messages to the right agent:
//! 1. **Thread-id direct mapping** — TG forum supergroup `message_thread_id`
//!    looked up against `AgentSpec.thread_id`. Hits dispatch immediately.
//!    Canonical 99% path under the forum-supergroup deployment.
//! 2. **Supervisor active orchestrator** — when `thread_id` is `None` (General
//!    topic / DM) and `routing.supervisor_agent` is configured, dispatch
//!    directly there. Supervisor itself decides whether to handle or delegate.
//! 3. **Keyword pre-filter** — when no thread + no supervisor.
//! 4. **LLM classifier** — when no keyword hit.
//! 5. **Fallback agent** — when classifier fails or returns unknown agent.
//! 6. **Boundary check** — final gate; if the chosen agent does not allow
//!    the source role, the decision is marked `allowed = false`.

#![allow(dead_code)]

pub mod boundary;
pub mod claude_classifier;
pub mod factory;
pub mod follow;
pub mod selection;
pub use claude_classifier::ClaudeClassifier;
pub mod classifier;
pub mod codex_classifier;
pub mod gemini_classifier;

pub use boundary::{check_role, BoundaryVerdict};
pub use classifier::{Classifier, ClassifierError, Classification, MockClassifier, OpenAiClassifier};
pub use codex_classifier::CodexClassifier;
pub use gemini_classifier::GeminiClassifier;

use crate::agents::LoadedAgent;
use crate::config::RoutingConfig;

/// How the router decided which agent to dispatch to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionMode {
    /// Routed by explicit TG forum thread_id → agent mapping (priority 1).
    Thread,
    /// Routed to the configured supervisor agent (General topic active
    /// orchestrator). Bypasses keyword + classifier — supervisor itself
    /// decides whether to handle or delegate.
    Supervisor,
    /// Routed by keyword pre-filter.
    Keyword,
    /// Routed by LLM classifier.
    Implicit,
    /// No agent matched; fallback used.
    Fallback,
}

/// Result of a routing decision.
#[derive(Debug, Clone)]
pub struct Decision {
    /// Selected agent name.
    pub agent: String,
    /// How the choice was made.
    pub mode: DecisionMode,
    /// Confidence score 0.0–1.0 (1.0 for keyword / fallback).
    pub confidence: f32,
    /// Whether the source role is allowed to address the chosen agent.
    /// `false` = the bot must refuse / silently drop.
    pub allowed: bool,
    /// Boundary verdict for diagnostic / audit purposes.
    pub boundary_verdict: BoundaryVerdict,
}

/// Errors that prevent any decision being reached at all.
#[derive(Debug, thiserror::Error)]
pub enum RouteError {
    /// Configured `fallback_agent` not present in the loaded agent list.
    #[error("fallback agent {0:?} not found in loaded agents")]
    FallbackMissing(String),
    /// Routing must not use a catalog older than the registered configuration.
    #[error("話題目錄已變更或無法讀取；請由 owner 執行 /restart 載入最新設定")]
    CatalogChanged,
    /// Classifier failed AND fallback was unusable. Indicates a config bug.
    #[error("classifier error and no usable fallback: {0}")]
    Classifier(#[from] ClassifierError),
}

/// Top-level router.
pub struct Router<'a> {
    agents: &'a [LoadedAgent],
    routing: &'a RoutingConfig,
    classifier: Option<std::sync::Arc<dyn Classifier>>,
    catalog_path: Option<std::path::PathBuf>,
    /// Rate limit on the "classifier failed" warning for General messages.
    failures: &'a follow::WarnGate,
}

impl<'a> Router<'a> {
    /// Build a router from loaded agents + routing config + optional classifier.
    /// If `classifier` is `None`, ambiguous messages skip straight to fallback.
    /// Classifier is `Arc`-shared so teloxide can build a Router per inbound
    /// without cloning the (potentially expensive) classifier state.
    pub fn new(
        agents: &'a [LoadedAgent],
        routing: &'a RoutingConfig,
        classifier: Option<std::sync::Arc<dyn Classifier>>,
    ) -> Self {
        Self {
            agents,
            routing,
            classifier,
            catalog_path: None,
            failures: &follow::GENERAL_FAILURES,
        }
    }

    /// Check the registered directory before classification; edits require the
    /// existing restart flow so dispatch and authorization share one snapshot.
    pub fn with_catalog_path(mut self, path: std::path::PathBuf) -> Self {
        self.catalog_path = Some(path); self
    }

    fn catalog_is_current(&self) -> bool {
        use crate::config::{ConfigSource, YamlConfigSource};
        let Some(path) = &self.catalog_path else { return true; };
        let Ok(cfg) = YamlConfigSource::from_path(path).load() else { return false; };
        cfg.agents.len() == self.agents.len() && cfg.agents.iter().all(|spec| {
            self.agents.iter().any(|a| a.handle.name == spec.name && a.thread_id == spec.thread_id
                && a.routing.keywords == spec.routing.keywords
                && a.routing.llm_classifier == spec.routing.llm_classifier
                && a.boundary.allowed_roles == spec.boundary.allowed_roles
                && a.boundary.cannot_share_with == spec.boundary.cannot_share_with)
        })
    }

    fn classifier_text(&self, text: &str, role: &str) -> String {
        let directory: Vec<_> = self.agents.iter()
            .filter(|a| a.routing.llm_classifier && check_role(a, role) == BoundaryVerdict::Allowed)
            .map(|a| serde_json::json!({"name":a.handle.name,"thread_id":a.thread_id,"keywords":a.routing.keywords}))
            .collect();
        format!("Current authorized topic directory: {}\nUser message: {}", serde_json::to_string(&directory).unwrap_or_default(), text)
    }

    /// Route `text` from `source_role` to an agent.
    ///
    /// `thread_id` is the TG forum supergroup `message_thread_id` if present.
    /// When supplied and mapped to an agent in config, that agent wins
    /// immediately — no keyword or classifier work runs. This is the
    /// canonical 99% path under the forum-supergroup deployment.
    pub async fn route(
        &self,
        text: &str,
        source_role: &str,
        thread_id: Option<i64>,
    ) -> Result<Decision, RouteError> {
        // 1. Thread-id direct mapping (forum supergroup priority-1 routing).
        if let Some(tid) = thread_id {
            if let Some(agent) = self.find_agent_by_thread(tid) {
                return Ok(self.with_boundary(agent, DecisionMode::Thread, 1.0, source_role));
            }
        }

        if self.classifier.is_some() && !self.catalog_is_current() { return Err(RouteError::CatalogChanged); }
        let classifier_text = self.classifier_text(text, source_role);

        if thread_id.is_none() {
            // 2a. Classifier-first.
            if let Some(classifier) = &self.classifier {
                let candidates: Vec<&str> = self
                    .agents
                    .iter()
                    .filter(|a| a.routing.llm_classifier && check_role(a, source_role) == BoundaryVerdict::Allowed)
                    .map(|a| a.handle.name.as_str())
                    .collect();
                if !candidates.is_empty() {
                    match classifier.classify(&classifier_text, &candidates).await {
                        Ok(c) if c.confidence >= self.routing.confidence_high => {
                            if let Some(agent) = self.find_agent(&c.agent) {
                                return Ok(self.with_boundary(
                                    agent,
                                    DecisionMode::Implicit,
                                    c.confidence,
                                    source_role,
                                ));
                            }
                            // Classifier named a missing agent — fall through
                            // to supervisor.
                        }
                        Ok(_) => {
                            // Low / medium confidence → supervisor handles.
                        }
                        Err(failure) => {
                            // Classifier failure — supervisor handles. Say
                            // so, or a backend that is down looks the same as
                            // one that is unsure. Through the gate: a dead
                            // backend fails on every General message.
                            //
                            // The kind of failure and the size of its message
                            // are written, not the message: a backend's error
                            // output can repeat the prompt it was given — the
                            // user's text and the topic directory.
                            if let Some(held_back) = self.failures.admit(std::time::Instant::now()) {
                                tracing::warn!(
                                    target: "kage::router",
                                    kind = failure.kind(),
                                    detail_chars = failure.to_string().chars().count(),
                                    held_back,
                                    "classifier failed on a General message — the supervisor handles it (routing is degraded)"
                                );
                            }
                        }
                    }
                }
            }
            // 2b. Supervisor fallback.
            if let Some(name) = self.routing.supervisor_agent.as_deref() {
                if let Some(agent) = self.find_agent(name) {
                    return Ok(self.with_boundary(
                        agent,
                        DecisionMode::Supervisor,
                        1.0,
                        source_role,
                    ));
                }
                // supervisor_agent set but not found in loaded list — fall
                // through to keyword/fallback rather than panicking. Validator
                // should have caught this; if it didn't, audit will tell us.
            }
        }

        // 3. Keyword pre-filter (no supervisor / agent name typo / has thread).
        if let Some(agent) = self.keyword_match(text) {
            return Ok(self.with_boundary(agent, DecisionMode::Keyword, 1.0, source_role));
        }

        // 3. LLM classifier
        if let Some(classifier) = &self.classifier {
            let candidates: Vec<&str> = self
                .agents
                .iter()
                .filter(|a| a.routing.llm_classifier && check_role(a, source_role) == BoundaryVerdict::Allowed)
                .map(|a| a.handle.name.as_str())
                .collect();

            if !candidates.is_empty() {
                match classifier.classify(&classifier_text, &candidates).await {
                    Ok(c) => {
                        if let Some(agent) = self.find_agent(&c.agent) {
                            return Ok(self.with_boundary(
                                agent,
                                DecisionMode::Implicit,
                                c.confidence,
                                source_role,
                            ));
                        }
                        // Classifier returned a name not in loaded agents — fall through.
                    }
                    Err(ClassifierError::UnknownAgent(name)) => {
                        // The classifier answered, just with a name kage does
                        // not have. Worth saying: it usually means an agent
                        // was renamed and the classifier prompt still lists
                        // the old name.
                        tracing::warn!(
                            target: "kage::router",
                            returned = %name,
                            fallback = %self.routing.fallback_agent,
                            "classifier named an agent that is not loaded — routing to fallback"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            target: "kage::router",
                            error = %e,
                            fallback = %self.routing.fallback_agent,
                            "classifier failed — routing to fallback (routing is degraded)"
                        );
                        if self.find_agent(&self.routing.fallback_agent).is_none() {
                            return Err(RouteError::Classifier(e));
                        }
                    }
                }
            }
        }

        // 4. Fallback
        let fb = self
            .find_agent(&self.routing.fallback_agent)
            .ok_or_else(|| RouteError::FallbackMissing(self.routing.fallback_agent.clone()))?;
        Ok(self.with_boundary(fb, DecisionMode::Fallback, 1.0, source_role))
    }

    fn find_agent_by_thread(&self, thread_id: i64) -> Option<&LoadedAgent> {
        // 0 is the sentinel for "unset" — never match.
        if thread_id == 0 {
            return None;
        }
        self.agents.iter().find(|a| a.thread_id == thread_id)
    }

    fn keyword_match(&self, text: &str) -> Option<&LoadedAgent> {
        let lc = text.to_lowercase();
        let mut best: Option<(&LoadedAgent, usize)> = None;
        for agent in self.agents {
            let count = agent
                .routing
                .keywords
                .iter()
                .filter(|kw| lc.contains(&kw.to_lowercase()))
                .count();
            if count > 0 {
                let beat = best.map(|(_, c)| count > c).unwrap_or(true);
                if beat {
                    best = Some((agent, count));
                }
            }
        }
        best.map(|(a, _)| a)
    }

    fn find_agent(&self, name: &str) -> Option<&LoadedAgent> {
        self.agents.iter().find(|a| a.handle.name == name)
    }

    fn with_boundary(
        &self,
        agent: &LoadedAgent,
        mode: DecisionMode,
        confidence: f32,
        source_role: &str,
    ) -> Decision {
        let verdict = check_role(agent, source_role);
        Decision {
            agent: agent.handle.name.clone(),
            mode,
            confidence,
            allowed: matches!(verdict, BoundaryVerdict::Allowed),
            boundary_verdict: verdict,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_failing_classifier_is_logged_not_swallowed() {
        let src = include_str!("mod.rs");
        let at = src
            .find("Err(e) => {")
            .expect("classifier 的錯誤分支必須存在");
        let arm = &src[at..at + 1400];
        assert!(
            arm.contains("routing is degraded"),
            "分類器失敗卻不留痕跡，下次又會沒人發現：{arm}"
        );
        assert!(
            arm.contains("tracing::warn!"),
            "要用 warn 等級，info 會被日常訊息淹掉"
        );
    }

    use super::*;
    use crate::agents::AgentHandle;
    use crate::config::{AgentRouting, BoundarySpec};
    use std::path::PathBuf;

    fn agent(
        name: &str,
        keywords: Vec<&str>,
        allowed: Vec<&str>,
        forbidden: Vec<&str>,
        llm: bool,
    ) -> LoadedAgent {
        agent_thread(name, 0, keywords, allowed, forbidden, llm)
    }

    fn agent_thread(
        name: &str,
        thread_id: i64,
        keywords: Vec<&str>,
        allowed: Vec<&str>,
        forbidden: Vec<&str>,
        llm: bool,
    ) -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle {
                name: name.into(),
                repo_path: PathBuf::from(format!("/tmp/{name}")),
            },
            boundary: BoundarySpec {
                allowed_roles: allowed.into_iter().map(String::from).collect(),
                cannot_share_with: forbidden.into_iter().map(String::from).collect(),
                allowed_skills: None,
            },
            persistent_session: false,
            routing: AgentRouting {
                keywords: keywords.into_iter().map(String::from).collect(),
                llm_classifier: llm,
            },
            thread_id,
        }
    }

    fn routing(fallback: &str) -> RoutingConfig {
        RoutingConfig {
            classifier_model: "gpt-5-mini".into(),
            reviewer_model: "o3".into(),
            confidence_high: 0.85,
            confidence_medium: 0.60,
            fallback_agent: fallback.into(),
            supervisor_agent: None,
            cross_domain_unrestricted: false,
            debounce_seconds: 5,
        }
    }

    fn routing_with_supervisor(fallback: &str, supervisor: &str) -> RoutingConfig {
        let mut r = routing(fallback);
        r.supervisor_agent = Some(supervisor.into());
        r
    }

    fn failing_classifier() -> std::sync::Arc<dyn Classifier> {
        std::sync::Arc::new(MockClassifier { response: Err(ClassifierError::Api("down".into())) })
    }

    /// A General message whose classification fails still reaches the
    /// supervisor, and the failure is written down — once per interval, not
    /// once per message.
    #[tokio::test]
    async fn a_failed_general_classification_is_warned_about_but_not_on_every_message() {
        let (logs, _guard) = crate::bot::stream::test_support::capture_logs();
        let agents = vec![
            agent_thread("finance", 12, vec![], vec!["owner"], vec![], true),
            agent_thread("supervisor", 1, vec![], vec!["owner"], vec![], false),
        ];
        let cfg = routing_with_supervisor("supervisor", "supervisor");
        let gate = follow::WarnGate::new();
        let mut router = Router::new(&agents, &cfg, Some(failing_classifier()));
        router.failures = &gate;
        for _ in 0..4 {
            let d = router.route("hello", "owner", None).await.unwrap();
            assert_eq!(d.agent, "supervisor");
            assert_eq!(d.mode, DecisionMode::Supervisor);
        }
        let out = logs.take();
        assert_eq!(out.matches("classifier failed on a General message").count(), 1, "{out}");
        // The line says what kind of failure it was, but not the backend's
        // own words: those can repeat the message being classified.
        assert!(out.contains("kind=") && out.contains("api"), "{out}");
        assert!(!out.contains("mock error"), "the error text must stay out of the log: {out}");
        // Once the interval has passed the next failure is written again,
        // with how many were held back in between.
        let later = std::time::Instant::now() + follow::WarnGate::EVERY;
        assert_eq!(gate.admit(later), Some(3));
    }

    /// Routers are built per message; a gate of their own would never hold
    /// anything back. Every router must share the one process-wide gate.
    #[test]
    fn every_router_shares_the_one_failure_gate() {
        let agents = vec![agent("finance", vec![], vec!["owner"], vec![], true)];
        let cfg = routing("finance");
        let a = Router::new(&agents, &cfg, None);
        let b = Router::new(&agents, &cfg, Some(failing_classifier()));
        assert!(std::ptr::eq(a.failures, &follow::GENERAL_FAILURES));
        assert!(std::ptr::eq(b.failures, &follow::GENERAL_FAILURES));
    }

    #[tokio::test]
    async fn keyword_match_routes_directly() {
        let agents = vec![
            agent("finance", vec!["股票", "投資"], vec!["owner"], vec![], true),
            agent("art", vec!["畫筆", "畫紙"], vec!["owner"], vec![], true),
        ];
        let cfg = routing("art");
        let router = Router::new(&agents, &cfg, None);

        let d = router.route("今天買了一張 demo1 投資", "owner", None).await.unwrap();
        assert_eq!(d.agent, "finance");
        assert_eq!(d.mode, DecisionMode::Keyword);
        assert_eq!(d.confidence, 1.0);
        assert!(d.allowed);
    }

    #[tokio::test]
    async fn keyword_picks_highest_match_count() {
        let agents = vec![
            agent("finance", vec!["錢"], vec!["owner"], vec![], true),
            agent(
                "art",
                vec!["畫筆", "顏料"],
                vec!["owner"],
                vec![],
                true,
            ),
        ];
        let cfg = routing("finance");
        let router = Router::new(&agents, &cfg, None);

        let d = router
            .route("買畫筆和顏料要花多少錢", "owner", None)
            .await
            .unwrap();
        assert_eq!(d.agent, "art"); // 2 hits vs 1
    }

    #[tokio::test]
    async fn no_keyword_no_classifier_uses_fallback() {
        let agents = vec![
            agent("finance", vec!["股票"], vec!["owner"], vec![], true),
            agent("supervisor", vec![], vec!["owner"], vec![], false),
        ];
        let cfg = routing("supervisor");
        let router = Router::new(&agents, &cfg, None);

        let d = router.route("hi how are you", "owner", None).await.unwrap();
        assert_eq!(d.agent, "supervisor");
        assert_eq!(d.mode, DecisionMode::Fallback);
    }

    #[tokio::test]
    async fn classifier_picks_when_no_keyword_match() {
        let agents = vec![
            agent("finance", vec!["股票"], vec!["owner"], vec![], true),
            agent("art", vec!["畫筆"], vec!["owner"], vec![], true),
        ];
        let cfg = routing("finance");
        let mock = MockClassifier::returning("art", 0.78);
        let router = Router::new(&agents, &cfg, Some(std::sync::Arc::new(mock)));

        let d = router.route("怎麼樣會聰明一點", "owner", None).await.unwrap();
        assert_eq!(d.agent, "art");
        assert_eq!(d.mode, DecisionMode::Implicit);
        assert!((d.confidence - 0.78).abs() < 1e-6);
    }

    #[tokio::test]
    async fn classifier_unknown_agent_falls_back() {
        let agents = vec![
            agent("finance", vec![], vec!["owner"], vec![], true),
            agent("art", vec![], vec!["owner"], vec![], true),
        ];
        let cfg = routing("finance");
        let mock = MockClassifier::returning("ghost", 0.99);
        let router = Router::new(&agents, &cfg, Some(std::sync::Arc::new(mock)));

        let d = router.route("any text", "owner", None).await.unwrap();
        assert_eq!(d.agent, "finance");
        assert_eq!(d.mode, DecisionMode::Fallback);
    }

    #[tokio::test]
    async fn boundary_blocks_unauthorized_role() {
        let agents = vec![agent(
            "finance",
            vec!["股票"],
            vec!["owner"],
            vec![],
            true,
        )];
        let cfg = routing("finance");
        let router = Router::new(&agents, &cfg, None);

        let d = router.route("買股票", "stranger", None).await.unwrap();
        assert_eq!(d.agent, "finance");
        assert!(!d.allowed);
        assert_eq!(d.boundary_verdict, BoundaryVerdict::Denied);
    }

    #[tokio::test]
    async fn boundary_forbidden_marks_blocked() {
        let agents = vec![agent(
            "finance",
            vec!["股票"],
            vec!["owner"],
            vec!["partner"],
            true,
        )];
        let cfg = routing("finance");
        let router = Router::new(&agents, &cfg, None);

        let d = router.route("買股票", "partner", None).await.unwrap();
        assert!(!d.allowed);
        assert_eq!(d.boundary_verdict, BoundaryVerdict::Forbidden);
    }

    #[tokio::test]
    async fn classifier_excludes_opted_out_agents() {
        let agents = vec![
            agent("finance", vec![], vec!["owner"], vec![], false), // opt-out
            agent("art", vec![], vec!["owner"], vec![], true),
        ];
        let cfg = routing("finance");
        let mock = MockClassifier::returning("art", 0.7);
        let router = Router::new(&agents, &cfg, Some(std::sync::Arc::new(mock)));

        let d = router.route("anything", "owner", None).await.unwrap();
        // Even though finance is fallback, mock picked art out of llm-eligible.
        assert_eq!(d.agent, "art");
    }

    #[tokio::test]
    async fn missing_fallback_agent_errors() {
        let agents = vec![agent("finance", vec![], vec!["owner"], vec![], true)];
        let cfg = routing("ghost"); // not present
        let router = Router::new(&agents, &cfg, None);

        let err = router.route("hi", "owner", None).await.unwrap_err();
        assert!(matches!(err, RouteError::FallbackMissing(_)));
    }

    #[tokio::test]
    async fn thread_id_match_routes_directly() {
        let agents = vec![
            agent_thread("finance", 12, vec!["錢"], vec!["owner"], vec![], true),
            agent_thread("art", 13, vec!["畫筆"], vec!["owner"], vec![], true),
        ];
        let cfg = routing("art");
        let router = Router::new(&agents, &cfg, None);

        // Thread 12 wins regardless of message content.
        let d = router
            .route("這條訊息全是畫筆 keyword", "owner", Some(12))
            .await
            .unwrap();
        assert_eq!(d.agent, "finance");
        assert_eq!(d.mode, DecisionMode::Thread);
        assert_eq!(d.confidence, 1.0);
    }

    #[tokio::test]
    async fn thread_id_zero_falls_through_to_keyword() {
        let agents = vec![
            agent_thread("finance", 12, vec!["錢"], vec!["owner"], vec![], true),
        ];
        let cfg = routing("finance");
        let router = Router::new(&agents, &cfg, None);

        let d = router
            .route("我要查錢", "owner", Some(0))
            .await
            .unwrap();
        // 0 is sentinel — should NOT match thread 12. Keyword "錢" wins.
        assert_eq!(d.mode, DecisionMode::Keyword);
    }

    #[tokio::test]
    async fn unmapped_thread_id_falls_through() {
        let agents = vec![
            agent_thread("finance", 12, vec!["錢"], vec!["owner"], vec![], true),
        ];
        let cfg = routing("finance");
        let router = Router::new(&agents, &cfg, None);

        // thread 99 isn't mapped — should fall to keyword (which matches).
        let d = router
            .route("我要查錢", "owner", Some(99))
            .await
            .unwrap();
        assert_eq!(d.mode, DecisionMode::Keyword);
    }

    #[tokio::test]
    async fn supervisor_routes_general_topic_directly() {
        let agents = vec![
            agent_thread("finance", 12, vec!["錢"], vec!["owner"], vec![], true),
            agent_thread("supervisor", 1, vec![], vec!["owner"], vec![], true),
        ];
        let cfg = routing_with_supervisor("supervisor", "supervisor");
        let router = Router::new(&agents, &cfg, None);

        // No thread_id (General) + supervisor configured → goes to supervisor
        // even when keyword "錢" would otherwise match finance.
        let d = router
            .route("我要查錢", "owner", None)
            .await
            .unwrap();
        assert_eq!(d.agent, "supervisor");
        assert_eq!(d.mode, DecisionMode::Supervisor);
    }

    #[tokio::test]
    async fn supervisor_skipped_when_thread_id_present() {
        let agents = vec![
            agent_thread("finance", 12, vec![], vec!["owner"], vec![], true),
            agent_thread("supervisor", 1, vec![], vec!["owner"], vec![], true),
        ];
        let cfg = routing_with_supervisor("supervisor", "supervisor");
        let router = Router::new(&agents, &cfg, None);

        // thread 12 has a direct mapping — wins over supervisor.
        let d = router
            .route("anything", "owner", Some(12))
            .await
            .unwrap();
        assert_eq!(d.agent, "finance");
        assert_eq!(d.mode, DecisionMode::Thread);
    }

    #[tokio::test]
    async fn supervisor_missing_falls_through_gracefully() {
        let agents = vec![
            agent_thread("finance", 12, vec!["錢"], vec!["owner"], vec![], true),
        ];
        // supervisor name set but no such agent loaded → fall through.
        let cfg = routing_with_supervisor("finance", "ghost");
        let router = Router::new(&agents, &cfg, None);

        let d = router.route("我要查錢", "owner", None).await.unwrap();
        // Falls through to keyword.
        assert_eq!(d.mode, DecisionMode::Keyword);
        assert_eq!(d.agent, "finance");
    }
    #[test]
    fn classifier_directory_excludes_forbidden_topics_and_contains_current_labels() {
        let agents=vec![agent_thread("Current",4,vec!["budget"],vec!["father"],vec![],true),
            agent_thread("Private",5,vec!["secret"],vec!["owner"],vec![],true)];
        let cfg=routing("Current");let r=Router::new(&agents,&cfg,None);
        let prompt=r.classifier_text("hello","father");
        assert!(prompt.contains("Current") && prompt.contains("budget") && prompt.contains("thread_id"));
        assert!(!prompt.contains("Private") && !prompt.contains("secret"));
    }

    #[tokio::test]
    async fn changed_registered_directory_is_rejected_before_using_stale_names() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("config.yaml");
        let raw=r#"
version: 1
roles: {owner: {chat_id: -100000001, user_id: 100000001}}
agents:
  - name: Current
    repo_path: ./agents/current
    thread_id: 4
    routing: {keywords: [budget], llm_classifier: true}
    boundary: {allowed_roles: [owner]}
kokoro: {path: ./agents/current}
routing: {classifier_model: unused, reviewer_model: unused, fallback_agent: Current}
reviewer: {pii_patterns_file: ./reviewer/pii.yaml}
audit: {}
admin: {enabled_actions: []}
"#;
        std::fs::write(&path,raw).unwrap();
        let agents=vec![agent_thread("Current",4,vec!["budget"],vec!["owner"],vec![],true)];
        let cfg=routing("Current");let r=Router::new(&agents,&cfg,Some(std::sync::Arc::new(MockClassifier::returning("Current",0.99)))).with_catalog_path(path.clone());
        assert!(r.catalog_is_current());
        assert!(r.route("hi","owner",None).await.is_ok());
        std::fs::write(&path,raw.replace("Current","Renamed")).unwrap();
        assert!(matches!(r.route("hi","owner",None).await,Err(RouteError::CatalogChanged)));
        assert_eq!(r.route("hi","owner",Some(4)).await.unwrap().mode,DecisionMode::Thread);
    }

}
