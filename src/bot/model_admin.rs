
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::warn;

use crate::config::DispatcherKind;
use crate::router::selection::ClassifierChoice;

/// One agent's override: which dispatcher + (optional) which model.
/// `model: None` means "this dispatcher, vendor default model" so the
/// user can pick "claude" without committing to a specific revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOverride {
    /// Dispatcher backend.
    pub dispatcher: DispatcherKind,
    /// Optional model id passed to that dispatcher.
    #[serde(default)]
    pub model: Option<String>,
}

/// Shared in-memory map from agent name → override, plus the disk path
/// for atomic persistence. Cloning is cheap (refcount bump).
#[derive(Clone, Debug)]
pub struct ModelOverrides {
    inner: Arc<Mutex<HashMap<String, ModelOverride>>>,
    path: Option<PathBuf>,
}

impl Default for ModelOverrides {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            path: None,
        }
    }
}

impl ModelOverrides {
    /// Empty in-memory map, no persistence (for tests).
    pub fn new() -> Self {
        Self::default()
    }

    /// Load (or start empty) from disk. Missing file = empty start.
    /// Unreadable / unparseable file warn-logs and starts empty so
    /// boot doesn't fail on a corrupted override.
    pub fn from_file(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let inner = match std::fs::read_to_string(&path) {
            Ok(s) => match serde_json::from_str::<HashMap<String, ModelOverride>>(&s) {
                Ok(map) => map,
                Err(e) => {
                    warn!(
                        target: "kage::bot::model_admin",
                        path = %path.display(),
                        error = %e,
                        "model_overrides.json parse failed — starting empty"
                    );
                    HashMap::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => {
                warn!(
                    target: "kage::bot::model_admin",
                    path = %path.display(),
                    error = %e,
                    "model_overrides.json read failed — starting empty"
                );
                HashMap::new()
            }
        };
        Self {
            inner: Arc::new(Mutex::new(inner)),
            path: Some(path),
        }
    }

    /// Look up an agent's override. `None` = no override (use the
    /// config.yaml value or fallback).
    pub async fn get(&self, agent: &str) -> Option<ModelOverride> {
        self.inner.lock().await.get(agent).cloned()
    }

    /// Snapshot every override as `(agent, override)` pairs. Used by
    /// boot to apply on top of `AgentSpec` before building dispatchers.
    pub async fn snapshot(&self) -> Vec<(String, ModelOverride)> {
        self.inner
            .lock()
            .await
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Set or replace an override, persist if a disk path is configured.
    /// Persist failure is best-effort logged — the in-memory map stays
    /// authoritative for this run.
    pub async fn set(&self, agent: impl Into<String>, value: ModelOverride) {
        let agent = agent.into();
        {
            let mut guard = self.inner.lock().await;
            guard.insert(agent, value);
            if let Some(path) = &self.path {
                if let Err(e) = persist(&guard, path) {
                    warn!(
                        target: "kage::bot::model_admin",
                        path = %path.display(),
                        error = %e,
                        "model_overrides.json write failed (in-memory still authoritative)"
                    );
                }
            }
        }
    }

    /// Remove an override (revert to config.yaml or fallback for this
    /// agent). No-op if the agent had no override.
    pub async fn clear(&self, agent: &str) {
        let mut guard = self.inner.lock().await;
        if guard.remove(agent).is_some() {
            if let Some(path) = &self.path {
                if let Err(e) = persist(&guard, path) {
                    warn!(
                        target: "kage::bot::model_admin",
                        path = %path.display(),
                        error = %e,
                        "model_overrides.json write failed after clear"
                    );
                }
            }
        }
    }

    /// Apply the same override to every agent in `agents`. Replaces
    /// prior overrides for those agents. Persists once at the end.
    pub async fn set_all<I>(&self, agents: I, value: ModelOverride)
    where
        I: IntoIterator<Item = String>,
    {
        let mut guard = self.inner.lock().await;
        for a in agents {
            guard.insert(a, value.clone());
        }
        if let Some(path) = &self.path {
            if let Err(e) = persist(&guard, path) {
                warn!(
                    target: "kage::bot::model_admin",
                    path = %path.display(),
                    error = %e,
                    "model_overrides.json write failed in set_all"
                );
            }
        }
    }

    /// Drop every override and persist the empty map.
    pub async fn clear_all(&self) {
        let mut guard = self.inner.lock().await;
        guard.clear();
        if let Some(path) = &self.path {
            if let Err(e) = persist(&guard, path) {
                warn!(
                    target: "kage::bot::model_admin",
                    path = %path.display(),
                    error = %e,
                    "model_overrides.json write failed in clear_all"
                );
            }
        }
    }
}

/// R30 Phase C — apply persisted overrides on top of the config.yaml
/// `AgentSpec` list before kage builds per-agent dispatchers.
///
/// For each `(agent_name → ModelOverride)` entry in `overrides`,
/// rewrite the matching spec's `dispatcher` (override wins) and
/// `model` (override wins iff `Some`, leaving config's model intact
/// when override says "use vendor default"). Specs with no matching
/// override pass through unchanged. Overrides naming an agent that
/// doesn't exist are silently dropped — config.yaml is authoritative
/// for agent list; the override file only carries dispatcher/model
/// choices.
///
/// Pure function (no I/O) so the test suite covers the merge logic
/// without spinning up tokio + reading json.
pub fn apply_overrides_to_specs(
    mut specs: Vec<crate::config::AgentSpec>,
    overrides: &std::collections::HashMap<String, ModelOverride>,
) -> Vec<crate::config::AgentSpec> {
    for spec in specs.iter_mut() {
        if let Some(ov) = overrides.get(&spec.name) {
            spec.dispatcher = Some(ov.dispatcher);
            if let Some(m) = &ov.model {
                spec.model = Some(m.clone());
            }
        }
    }
    specs
}

/// Baseline (config.yaml) spec for one agent — `agents[].dispatcher` +
/// `agents[].model` BEFORE any runtime override. `/model → 清除 override`
/// rebuilds from here without a restart.
pub type BaselineSpec = (Option<DispatcherKind>, Option<String>);

pub async fn current_kind(
    overrides: &ModelOverrides,
    baseline: &std::collections::HashMap<String, BaselineSpec>,
    fallback: Option<DispatcherKind>,
    agent: &str,
) -> Option<DispatcherKind> {
    if let Some(ov) = overrides.get(agent).await {
        return Some(ov.dispatcher);
    }
    baseline.get(agent).and_then(|(kind, _)| *kind).or(fallback)
}

/// The kind `KAGE_DISPATCHER` selects for agents with no `dispatcher:` of
/// their own — the same spelling and the same default (`claude`) as
/// `build_dispatcher` in main.rs. An unknown value → `None` (boot would have
/// refused it anyway).
pub fn env_fallback_kind(raw: Option<&str>) -> Option<DispatcherKind> {
    let raw = raw.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("claude");
    serde_yaml::from_str::<DispatcherKind>(raw).ok()
}

/// What a hot apply actually did — drives the `/model` confirmation copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// Dispatcher swapped in the live router — the next message uses it.
    Hot,
    /// Only persisted. The name isn't an interactive agent (e.g. `cron`),
    /// so its consumer picks the value up through its own path / restart.
    PersistedOnly,
}

pub struct ModelHotReload {
    router: Arc<crate::bot::DispatcherRouter>,
    factory: crate::cron::scheduler::DispatcherFactory,
    store: ModelOverrides,
    baseline: HashMap<String, BaselineSpec>,
}

impl ModelHotReload {
    /// Wire the four collaborators. `store` MUST be the same instance the
    /// boot path loaded (a fresh `from_file` here would fork the truth).
    pub fn new(
        router: Arc<crate::bot::DispatcherRouter>,
        factory: crate::cron::scheduler::DispatcherFactory,
        store: ModelOverrides,
        baseline: HashMap<String, BaselineSpec>,
    ) -> Self {
        Self {
            router,
            factory,
            store,
            baseline,
        }
    }

    /// The shared override store (for display paths — snapshot, never
    /// a fresh `from_file`).
    pub fn store(&self) -> &ModelOverrides {
        &self.store
    }

    /// Set + persist + hot-swap one agent.
    pub async fn set(
        &self,
        agent: &str,
        kind: DispatcherKind,
        model: Option<String>,
    ) -> Result<Applied, String> {
        self.store
            .set(
                agent.to_string(),
                ModelOverride {
                    dispatcher: kind,
                    model: model.clone(),
                },
            )
            .await;
        if !self.baseline.contains_key(agent) {
            return Ok(Applied::PersistedOnly);
        }
        let d = (self.factory)(kind, model).await?;
        self.router.swap(agent, d).await;
        Ok(Applied::Hot)
    }

    /// Clear one agent's override + fall back to its config.yaml baseline
    /// (rebuild) or the shared fallback dispatcher (remove), live.
    pub async fn clear(&self, agent: &str) -> Result<Applied, String> {
        self.store.clear(agent).await;
        let Some(spec) = self.baseline.get(agent) else {
            return Ok(Applied::PersistedOnly);
        };
        match spec {
            (Some(kind), model) => {
                let d = (self.factory)(*kind, model.clone()).await?;
                self.router.swap(agent, d).await;
            }
            (None, _) => self.router.remove(agent),
        }
        Ok(Applied::Hot)
    }

    /// Apply one override to many agents (the「全部 agent」sentinel).
    /// Returns `(hot, persisted_only, errors)`.
    pub async fn set_all(
        &self,
        agents: Vec<String>,
        kind: DispatcherKind,
        model: Option<String>,
    ) -> (usize, usize, Vec<String>) {
        let mut hot = 0usize;
        let mut persisted = 0usize;
        let mut errors = Vec::new();
        for agent in agents {
            match self.set(&agent, kind, model.clone()).await {
                Ok(Applied::Hot) => hot += 1,
                Ok(Applied::PersistedOnly) => persisted += 1,
                Err(e) => errors.push(format!("{agent}: {e}")),
            }
        }
        (hot, persisted, errors)
    }

    /// Clear every override and rebuild each baseline agent, live.
    /// Returns `(hot, persisted_only, errors)`.
    pub async fn clear_all(&self) -> (usize, usize, Vec<String>) {
        let snapshot = self.store.snapshot().await;
        self.store.clear_all().await;
        let mut hot = 0usize;
        let mut persisted = 0usize;
        let mut errors = Vec::new();
        // Overrides on non-interactive names (e.g. `cron`) are cleared on
        // disk only — count them honestly instead of pretending they went
        // live.
        for (name, _) in &snapshot {
            if !self.baseline.contains_key(name) {
                persisted += 1;
            }
        }
        for (name, spec) in self.baseline.clone() {
            match spec {
                (Some(kind), model) => match (self.factory)(kind, model).await {
                    Ok(d) => {
                        self.router.swap(&name, d).await;
                        hot += 1;
                    }
                    Err(e) => errors.push(format!("{name}: {e}")),
                },
                (None, _) => {
                    self.router.remove(&name);
                    hot += 1;
                }
            }
        }
        (hot, persisted, errors)
    }
}

fn persist(
    map: &HashMap<String, ModelOverride>,
    path: &Path,
) -> std::io::Result<()> {
    let body = serde_json::to_string_pretty(map).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn known_models(kind: DispatcherKind) -> Vec<&'static str> {
    crate::bot::model_catalog::model_ids(kind)
}

pub fn pickable_models(kind: DispatcherKind) -> Vec<String> {
    crate::bot::model_live::ids_for(kind)
}

pub fn picker_dispatchers() -> &'static [DispatcherKind] {
    &[
        DispatcherKind::Claude,
        DispatcherKind::CodexAppServer,
        DispatcherKind::Gemini,
    ]
}

/// TG `callback_data` cap is 64 bytes. We pack `mdl_s:<agent>:<kind>:<model>`
/// so an agent name `child` (9 bytes UTF-8) + dispatcher `claude` (6 bytes)
/// + model `claude-sonnet-4-6` (17 bytes) + prefix/separators (~8 bytes) =
/// ~40 bytes; fits comfortably. If a future model exceeds the budget the
/// picker truncates the list rather than overflow.
pub const CALLBACK_BUDGET: usize = 64;

/// Cap how many rows the inline keyboard ever shows. Beyond this the
/// operator should pick from the hardcoded list directly via config.
pub const MAX_PICKER_ROWS: usize = 10;

/// `/model` slash-command shape. Parallel to [`crate::bot::admin::EffortCommand`].
#[derive(Debug, PartialEq, Eq)]
pub enum ModelCommand {
    /// User typed `/model` (no args) — render the agent picker.
    AgentPicker,
}

/// Detect `/model` (case-insensitive, accepts `/model@<botname>`).
pub fn parse_model_command(text: &str) -> Option<ModelCommand> {
    let trimmed = text.trim();
    let head = trimmed.split('@').next().unwrap_or(trimmed);
    if head.eq_ignore_ascii_case(crate::bot::commands::CommandId::Model.keyword()) {
        Some(ModelCommand::AgentPicker)
    } else {
        None
    }
}

pub const ALL_AGENTS_SENTINEL: &str = "_all_";

#[derive(Debug, PartialEq, Eq)]
pub enum ModelCallback {
    /// Agent picked — render the model picker next.
    PickedAgent { agent: String },
    /// Final selection — commit + persist.
    PickedModel {
        /// Agent name (use [`ALL_AGENTS_SENTINEL`] for "all agents").
        agent: String,
        /// Chosen dispatcher kind.
        kind: DispatcherKind,
        /// Chosen model.
        model: String,
    },
    /// Clear an agent's override (or all overrides when agent ==
    /// [`ALL_AGENTS_SENTINEL`]).
    Clear { agent: String },
    UpdateClis,
    RouterMenu,
    /// Switch the routing classifier (a vendor, or off).
    RouterPick {
        /// The setting to switch to.
        choice: ClassifierChoice,
    },
    /// Forget the 分流 pick and follow the startup environment again.
    RouterClear,
    /// Cancel any menu.
    Cancel,
}

impl ModelCallback {
    /// Serialize for `callback_data`.
    pub fn to_data(&self) -> String {
        match self {
            ModelCallback::PickedAgent { agent } => format!("mdl_a:{agent}"),
            ModelCallback::PickedModel { agent, kind, model } => {
                let kind_str = dispatcher_kind_short(*kind);
                format!("mdl_s:{agent}:{kind_str}:{model}")
            }
            ModelCallback::Clear { agent } => format!("mdl_clr:{agent}"),
            ModelCallback::UpdateClis => "mdl_up".to_string(),
            ModelCallback::RouterMenu => "mdl_r".to_string(),
            ModelCallback::RouterPick { choice } => format!("mdl_rs:{}", choice.token()),
            ModelCallback::RouterClear => "mdl_rclr".to_string(),
            ModelCallback::Cancel => "mdl_c".to_string(),
        }
    }

    /// Parse `callback_data`. Returns `None` if not a model callback.
    pub fn from_data(data: &str) -> Option<Self> {
        if data == "mdl_c" {
            return Some(ModelCallback::Cancel);
        }
        if data == "mdl_up" {
            return Some(ModelCallback::UpdateClis);
        }
        if data == "mdl_r" {
            return Some(ModelCallback::RouterMenu);
        }
        if data == "mdl_rclr" {
            return Some(ModelCallback::RouterClear);
        }
        if let Some(token) = data.strip_prefix("mdl_rs:") {
            return ClassifierChoice::from_token(token)
                .map(|choice| ModelCallback::RouterPick { choice });
        }
        if let Some(agent) = data.strip_prefix("mdl_a:") {
            if agent.is_empty() {
                return None;
            }
            return Some(ModelCallback::PickedAgent {
                agent: agent.to_string(),
            });
        }
        if let Some(agent) = data.strip_prefix("mdl_clr:") {
            if agent.is_empty() {
                return None;
            }
            return Some(ModelCallback::Clear {
                agent: agent.to_string(),
            });
        }
        if let Some(rest) = data.strip_prefix("mdl_s:") {
            // Format: agent:kind:model. Agent name and model can each
            // legally contain `:` (rare) — but the protocol uses three
            // segments so we split-once twice from the start.
            let (agent, rest) = rest.split_once(':')?;
            let (kind_str, model) = rest.split_once(':')?;
            if agent.is_empty() || model.is_empty() {
                return None;
            }
            let kind = parse_dispatcher_kind_short(kind_str)?;
            return Some(ModelCallback::PickedModel {
                agent: agent.to_string(),
                kind,
                model: model.to_string(),
            });
        }
        None
    }
}

/// Short token form of [`DispatcherKind`] used in the callback wire
/// format. Keeps callback_data short enough to fit alongside agent
/// names and model ids inside TG's 64-byte cap.
fn dispatcher_kind_short(kind: DispatcherKind) -> &'static str {
    match kind {
        DispatcherKind::Claude => "cl",
        DispatcherKind::Codex => "cx",
        DispatcherKind::CodexAppServer => "cas",
        DispatcherKind::Gemini => "gm",
    }
}

/// Inverse of [`dispatcher_kind_short`].
///
/// Derived from that one table rather than repeating it. The second copy
/// used to `match s { … _ => None }`, which compiles fine when a kind is
/// added and then silently fails to parse its own callbacks — the /model
/// button for the new vendor would do nothing, with no error anywhere.
fn parse_dispatcher_kind_short(s: &str) -> Option<DispatcherKind> {
    DispatcherKind::ALL
        .iter()
        .copied()
        .find(|k| dispatcher_kind_short(*k) == s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn empty_overrides_returns_none() {
        let m = ModelOverrides::new();
        assert!(m.get("missing").await.is_none());
    }

    #[tokio::test]
    async fn set_and_get_roundtrips() {
        let m = ModelOverrides::new();
        m.set(
            "finance",
            ModelOverride {
                dispatcher: DispatcherKind::Claude,
                model: Some("claude-opus-4-7".into()),
            },
        )
        .await;
        let got = m.get("finance").await.unwrap();
        assert_eq!(got.dispatcher, DispatcherKind::Claude);
        assert_eq!(got.model, Some("claude-opus-4-7".into()));
    }

    #[tokio::test]
    async fn persists_to_disk_atomically() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("model_overrides.json");
        let m = ModelOverrides::from_file(&path);
        m.set(
            "supervisor",
            ModelOverride {
                dispatcher: DispatcherKind::Claude,
                model: Some("claude-opus-4-7".into()),
            },
        )
        .await;
        // Reload from disk in a separate instance.
        let m2 = ModelOverrides::from_file(&path);
        let got = m2.get("supervisor").await.unwrap();
        assert_eq!(got.dispatcher, DispatcherKind::Claude);
    }

    #[tokio::test]
    async fn clear_removes_override() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("model_overrides.json");
        let m = ModelOverrides::from_file(&path);
        m.set(
            "x",
            ModelOverride {
                dispatcher: DispatcherKind::Claude,
                model: None,
            },
        )
        .await;
        assert!(m.get("x").await.is_some());
        m.clear("x").await;
        assert!(m.get("x").await.is_none());
    }

    #[tokio::test]
    async fn corrupt_file_starts_empty() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("model_overrides.json");
        std::fs::write(&path, "{not valid json").unwrap();
        let m = ModelOverrides::from_file(&path);
        assert!(m.get("any").await.is_none());
    }

    #[test]
    fn parse_model_command_accepts_basic() {
        assert_eq!(
            parse_model_command("/model"),
            Some(ModelCommand::AgentPicker)
        );
        assert_eq!(
            parse_model_command("/MODEL"),
            Some(ModelCommand::AgentPicker)
        );
        assert_eq!(
            parse_model_command("/model@KageBot"),
            Some(ModelCommand::AgentPicker)
        );
        assert!(parse_model_command("not a command").is_none());
        assert!(parse_model_command("/effort").is_none());
    }

    #[test]
    fn callback_picked_agent_roundtrips() {
        let cb = ModelCallback::PickedAgent {
            agent: "supervisor".into(),
        };
        let s = cb.to_data();
        assert_eq!(ModelCallback::from_data(&s), Some(cb));
    }

    #[test]
    fn callback_picked_model_roundtrips() {
        let cb = ModelCallback::PickedModel {
            agent: "finance".into(),
            kind: DispatcherKind::Claude,
            model: "claude-opus-4-7".into(),
        };
        let s = cb.to_data();
        assert!(s.len() < CALLBACK_BUDGET, "fits under TG cap: {} > {}", s.len(), CALLBACK_BUDGET);
        assert_eq!(ModelCallback::from_data(&s), Some(cb));
    }

    #[test]
    fn callback_clear_roundtrips() {
        let cb = ModelCallback::Clear {
            agent: "x".into(),
        };
        let s = cb.to_data();
        assert_eq!(ModelCallback::from_data(&s), Some(cb));
    }

    #[test]
    fn callback_cancel_roundtrips() {
        assert_eq!(
            ModelCallback::from_data("mdl_c"),
            Some(ModelCallback::Cancel)
        );
        assert_eq!(ModelCallback::Cancel.to_data(), "mdl_c");
    }

    #[test]
    fn callback_rejects_malformed() {
        assert!(ModelCallback::from_data("mdl_a:").is_none());
        assert!(ModelCallback::from_data("mdl_s:agent:badkind:model").is_none());
        assert!(ModelCallback::from_data("mdl_s:agent").is_none());
        assert!(ModelCallback::from_data("eff_c").is_none());
    }

    #[test]
    fn cjk_agent_name_fits_under_64_byte_cap() {
        let cb = ModelCallback::PickedModel {
            agent: "child".into(),
            kind: DispatcherKind::Claude,
            model: "claude-sonnet-4-6".into(),
        };
        let s = cb.to_data();
        assert!(
            s.len() <= CALLBACK_BUDGET,
            "CJK agent name pushes us over: {} > {}",
            s.len(),
            CALLBACK_BUDGET
        );
        assert_eq!(ModelCallback::from_data(&s), Some(cb));
    }

    fn spec(name: &str, dispatcher: Option<DispatcherKind>, model: Option<&str>) -> crate::config::AgentSpec {
        crate::config::AgentSpec {
            name: name.to_string(),
            repo_path: std::path::PathBuf::from(format!("./agents/{name}")),
            thread_id: 0,
            persistent_session: false,
            default_effort: 3,
            dispatcher,
            model: model.map(String::from),
            routing: crate::config::AgentRouting::default(),
            boundary: crate::config::BoundarySpec::default(),
        }
    }

    #[test]
    fn apply_overrides_replaces_dispatcher_and_model() {
        let specs = vec![spec("finance", Some(DispatcherKind::Gemini), Some("gemini-2.5-flash"))];
        let mut ov = HashMap::new();
        ov.insert(
            "finance".to_string(),
            ModelOverride {
                dispatcher: DispatcherKind::Claude,
                model: Some("claude-opus-4-7".into()),
            },
        );
        let out = apply_overrides_to_specs(specs, &ov);
        assert_eq!(out[0].dispatcher, Some(DispatcherKind::Claude));
        assert_eq!(out[0].model.as_deref(), Some("claude-opus-4-7"));
    }

    #[test]
    fn apply_overrides_with_none_model_keeps_config_model() {
        // Override says "use Claude" but doesn't pin the model.
        // Expected: dispatcher swaps to Claude; config.yaml's model
        // stays so the operator doesn't lose their original pin
        // accidentally.
        let specs = vec![spec("finance", Some(DispatcherKind::Gemini), Some("gemini-2.5-pro"))];
        let mut ov = HashMap::new();
        ov.insert(
            "finance".to_string(),
            ModelOverride {
                dispatcher: DispatcherKind::Claude,
                model: None,
            },
        );
        let out = apply_overrides_to_specs(specs, &ov);
        assert_eq!(out[0].dispatcher, Some(DispatcherKind::Claude));
        assert_eq!(out[0].model.as_deref(), Some("gemini-2.5-pro"));
    }

    #[test]
    fn apply_overrides_passes_unmatched_specs_through_unchanged() {
        let specs = vec![spec("untouched", Some(DispatcherKind::Codex), Some("gpt-5"))];
        let mut ov = HashMap::new();
        ov.insert(
            "other_agent".to_string(),
            ModelOverride {
                dispatcher: DispatcherKind::Claude,
                model: Some("claude-opus-4-7".into()),
            },
        );
        let out = apply_overrides_to_specs(specs, &ov);
        assert_eq!(out[0].dispatcher, Some(DispatcherKind::Codex));
        assert_eq!(out[0].model.as_deref(), Some("gpt-5"));
    }

    #[test]
    fn apply_overrides_handles_spec_with_no_prior_dispatcher() {
        // Pre-R30, agent spec might have neither dispatcher nor model;
        // override should plant both.
        let specs = vec![spec("finance", None, None)];
        let mut ov = HashMap::new();
        ov.insert(
            "finance".to_string(),
            ModelOverride {
                dispatcher: DispatcherKind::Claude,
                model: Some("claude-sonnet-4-6".into()),
            },
        );
        let out = apply_overrides_to_specs(specs, &ov);
        assert_eq!(out[0].dispatcher, Some(DispatcherKind::Claude));
        assert_eq!(out[0].model.as_deref(), Some("claude-sonnet-4-6"));
    }

    #[test]
    fn known_models_per_kind_is_non_empty() {
        for kind in [
            DispatcherKind::Claude,
            DispatcherKind::Codex,
            DispatcherKind::CodexAppServer,
            DispatcherKind::Gemini,
        ] {
            assert!(!known_models(kind).is_empty(), "empty model list for {:?}", kind);
            assert!(known_models(kind).len() <= MAX_PICKER_ROWS);
        }
    }

    #[test]
    fn picker_dispatchers_excludes_cli_and_api_only_backends() {
        let picker = picker_dispatchers();
        // CodexAppServer must be present so users can flip codex agents.
        assert!(picker.contains(&DispatcherKind::CodexAppServer));
        // Codex CLI excluded — its Windows sandbox is broken and the
        // app-server path supersedes it.
        assert!(!picker.contains(&DispatcherKind::Codex));
        // Openai (API key) and Local were removed outright in v0.0.126 —
        // neither had a user and the subscription-only rule made the API-key
        // path permanently ineligible. The enum no longer has the variants,
        // so the compiler now enforces what this assertion used to.
    }
}

#[cfg(test)]
mod hot_reload_tests {
    use super::*;
    use crate::bot::dispatcher::{AgentDispatcher, MockDispatcher};
    use crate::bot::DispatcherRouter;
    use crate::config::DispatcherKind;
    use std::sync::Arc;

    fn agent(name: &str) -> crate::agents::LoadedAgent {
        crate::agents::LoadedAgent {
            handle: crate::agents::AgentHandle {
                name: name.into(),
                repo_path: std::path::PathBuf::from("/tmp"),
            },
            boundary: crate::config::BoundarySpec::default(),
            persistent_session: false,
            routing: crate::config::AgentRouting::default(),
            thread_id: 0,
        }
    }

    /// Factory whose built dispatchers reply "<Kind>/<model>" so a dispatch
    /// proves WHICH (kind, model) the router currently holds. `model ==
    /// "boom"` fails, for the durable-choice-on-error path.
    fn labelled_factory() -> crate::cron::scheduler::DispatcherFactory {
        Arc::new(move |kind, model| {
            Box::pin(async move {
                if model.as_deref() == Some("boom") {
                    return Err("factory exploded".to_string());
                }
                let label = format!("{kind:?}/{}", model.as_deref().unwrap_or("default"));
                Ok(Arc::new(MockDispatcher::returning(label)) as Arc<dyn AgentDispatcher>)
            })
        })
    }

    fn harness(
        dir: &std::path::Path,
        baseline: HashMap<String, BaselineSpec>,
    ) -> (Arc<DispatcherRouter>, ModelOverrides, ModelHotReload) {
        let fallback: Arc<dyn AgentDispatcher> = Arc::new(MockDispatcher::returning("fallback"));
        let mut map: HashMap<String, Arc<dyn AgentDispatcher>> = HashMap::new();
        map.insert(
            "a".to_string(),
            Arc::new(MockDispatcher::returning("boot")) as Arc<dyn AgentDispatcher>,
        );
        let router = Arc::new(DispatcherRouter::new(map, fallback));
        let store = ModelOverrides::from_file(dir.join("model_overrides.json"));
        let reload = ModelHotReload::new(
            router.clone(),
            labelled_factory(),
            store.clone(),
            baseline,
        );
        (router, store, reload)
    }

    fn baseline_a_opus() -> HashMap<String, BaselineSpec> {
        let mut b = HashMap::new();
        b.insert(
            "a".to_string(),
            (Some(DispatcherKind::Claude), Some("opus".to_string())),
        );
        b.insert("b".to_string(), (None, None));
        b
    }

    #[tokio::test]
    async fn set_swaps_live_router_and_persists_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (router, _store, reload) = harness(dir.path(), baseline_a_opus());
        let r = router.dispatch(&agent("a"), "owner", "hi").await.unwrap();
        assert_eq!(r.text, "boot");

        let applied = reload
            .set("a", DispatcherKind::Claude, Some("sonnet".to_string()))
            .await
            .unwrap();
        assert_eq!(applied, Applied::Hot);

        // Live router swapped — next dispatch, no restart.
        let r = router.dispatch(&agent("a"), "owner", "hi").await.unwrap();
        assert_eq!(r.text, "Claude/sonnet");

        // Durable on disk too.
        let body = std::fs::read_to_string(dir.path().join("model_overrides.json")).unwrap();
        assert!(body.contains("sonnet"), "override must persist: {body}");
    }

    #[tokio::test]
    async fn set_on_non_interactive_name_is_persisted_only() {
        let dir = tempfile::tempdir().unwrap();
        let (router, _store, reload) = harness(dir.path(), baseline_a_opus());
        let applied = reload
            .set("cron", DispatcherKind::Claude, Some("sonnet".to_string()))
            .await
            .unwrap();
        assert_eq!(applied, Applied::PersistedOnly);
        assert!(
            !router.has_explicit("cron"),
            "non-agent names must not be injected into the live router"
        );
        let body = std::fs::read_to_string(dir.path().join("model_overrides.json")).unwrap();
        assert!(body.contains("cron"));
    }

    #[tokio::test]
    async fn clear_rebuilds_config_baseline_live() {
        let dir = tempfile::tempdir().unwrap();
        let (router, store, reload) = harness(dir.path(), baseline_a_opus());
        reload
            .set("a", DispatcherKind::Claude, Some("sonnet".to_string()))
            .await
            .unwrap();

        let applied = reload.clear("a").await.unwrap();
        assert_eq!(applied, Applied::Hot);
        let r = router.dispatch(&agent("a"), "owner", "hi").await.unwrap();
        assert_eq!(
            r.text, "Claude/opus",
            "clear must rebuild the config.yaml baseline without a restart"
        );
        assert!(store.get("a").await.is_none(), "store entry must be gone");
    }

    #[tokio::test]
    async fn clear_removes_agent_without_baseline_dispatcher() {
        let dir = tempfile::tempdir().unwrap();
        let (router, _store, reload) = harness(dir.path(), baseline_a_opus());
        // Simulate a boot-time override on `b` (config has no dispatcher).
        reload
            .set("b", DispatcherKind::Claude, Some("sonnet".to_string()))
            .await
            .unwrap();
        assert!(router.has_explicit("b"));

        let applied = reload.clear("b").await.unwrap();
        assert_eq!(applied, Applied::Hot);
        assert!(!router.has_explicit("b"));
        let r = router.dispatch(&agent("b"), "owner", "hi").await.unwrap();
        assert_eq!(r.text, "fallback");
    }

    #[tokio::test]
    async fn factory_error_keeps_choice_durable_and_router_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (router, store, reload) = harness(dir.path(), baseline_a_opus());
        let err = reload
            .set("a", DispatcherKind::Claude, Some("boom".to_string()))
            .await
            .unwrap_err();
        assert!(err.contains("factory exploded"));
        // Choice persisted (a later /restart applies it) …
        assert_eq!(store.get("a").await.unwrap().model.as_deref(), Some("boom"));
        // … but the live router still runs the old dispatcher.
        let r = router.dispatch(&agent("a"), "owner", "hi").await.unwrap();
        assert_eq!(r.text, "boot");
    }

    #[tokio::test]
    async fn set_all_reports_hot_and_persisted_counts() {
        let dir = tempfile::tempdir().unwrap();
        let (_router, _store, reload) = harness(dir.path(), baseline_a_opus());
        let (hot, persisted, errors) = reload
            .set_all(
                vec!["a".to_string(), "b".to_string(), "cron".to_string()],
                DispatcherKind::Claude,
                Some("sonnet".to_string()),
            )
            .await;
        assert_eq!((hot, persisted), (2, 1));
        assert!(errors.is_empty());
    }

    #[tokio::test]
    async fn clear_all_rebuilds_every_baseline_agent() {
        let dir = tempfile::tempdir().unwrap();
        let (router, store, reload) = harness(dir.path(), baseline_a_opus());
        reload
            .set_all(
                vec!["a".to_string(), "b".to_string(), "cron".to_string()],
                DispatcherKind::Claude,
                Some("sonnet".to_string()),
            )
            .await;

        let (hot, persisted, errors) = reload.clear_all().await;
        assert_eq!((hot, persisted), (2, 1), "a+b live, cron disk-only");
        assert!(errors.is_empty());
        assert!(store.snapshot().await.is_empty());
        let r = router.dispatch(&agent("a"), "owner", "hi").await.unwrap();
        assert_eq!(r.text, "Claude/opus");
        let r = router.dispatch(&agent("b"), "owner", "hi").await.unwrap();
        assert_eq!(r.text, "fallback");
    }
    #[test]
    fn every_kind_survives_the_callback_round_trip() {
        // 短代碼是為了塞進 TG 的 64-byte callback_data 才存在的第二種拼法。
        // 第二種拼法就是第二份名冊，所以必須證明它跟第一份對得起來——
        // 而且是每一個 kind 都對得起來，不是抽查。
        //
        // 反向解析以前是自己 match 字串、`_ => None`。新增一個 kind 完全
        // 編得過，只是 /model 那顆按鈕按下去沒反應，哪裡都不會有錯誤。
        for k in crate::config::DispatcherKind::ALL {
            let short = dispatcher_kind_short(*k);
            assert!(
                !short.is_empty() && short.len() <= 3,
                "{k:?} 的短代碼是 {short:?}，callback_data 只有 64 bytes"
            );
            assert_eq!(
                parse_dispatcher_kind_short(short),
                Some(*k),
                "{k:?} 的短代碼 {short:?} 解不回原本的 kind"
            );
        }
        let mut shorts: Vec<&str> = crate::config::DispatcherKind::ALL
            .iter()
            .map(|k| dispatcher_kind_short(*k))
            .collect();
        shorts.sort_unstable();
        let n = shorts.len();
        shorts.dedup();
        assert_eq!(
            shorts.len(),
            n,
            "有兩個 kind 共用同一個短代碼，callback 會指錯人"
        );
    }


    #[tokio::test]
    async fn current_kind_is_override_then_config_then_env_fallback() {
        use std::collections::HashMap;
        let overrides = ModelOverrides::new();
        let mut baseline: HashMap<String, BaselineSpec> = HashMap::new();
        baseline.insert("總管".into(), (Some(DispatcherKind::Claude), None));
        baseline.insert("財務".into(), (None, None));
        let fb = Some(DispatcherKind::Gemini);
        assert_eq!(current_kind(&overrides, &baseline, fb, "總管").await, Some(DispatcherKind::Claude));
        assert_eq!(current_kind(&overrides, &baseline, fb, "財務").await, fb);
        assert_eq!(current_kind(&overrides, &baseline, fb, "沒這個").await, fb);
        overrides
            .set("總管", ModelOverride { dispatcher: DispatcherKind::CodexAppServer, model: None })
            .await;
        assert_eq!(
            current_kind(&overrides, &baseline, fb, "總管").await,
            Some(DispatcherKind::CodexAppServer),
            "a /model switch must be seen by the next scheduled job"
        );
    }

    #[test]
    fn env_fallback_kind_matches_build_dispatchers_spelling_and_default() {
        assert_eq!(env_fallback_kind(None), Some(DispatcherKind::Claude));
        assert_eq!(env_fallback_kind(Some("")), Some(DispatcherKind::Claude));
        assert_eq!(env_fallback_kind(Some("codex-app-server")), Some(DispatcherKind::CodexAppServer));
        assert_eq!(env_fallback_kind(Some("codex")), Some(DispatcherKind::Codex));
        assert_eq!(env_fallback_kind(Some("gemini")), Some(DispatcherKind::Gemini));
        assert_eq!(env_fallback_kind(Some("grok")), None);
    }


    #[test]
    fn router_callbacks_round_trip_and_fit_the_callback_budget() {
        use crate::bot::vendor::Vendor;
        let mut shapes = vec![
            ModelCallback::RouterMenu,
            ModelCallback::RouterClear,
            ModelCallback::RouterPick { choice: ClassifierChoice::Off },
        ];
        for v in Vendor::ALL {
            shapes.push(ModelCallback::RouterPick { choice: ClassifierChoice::Vendor(*v) });
        }
        let mut seen = std::collections::HashSet::new();
        for shape in shapes {
            let data = shape.to_data();
            assert!(data.len() <= CALLBACK_BUDGET, "{data}");
            assert!(seen.insert(data.clone()), "two shapes share {data}");
            assert_eq!(ModelCallback::from_data(&data), Some(shape), "{data}");
        }
    }

    #[test]
    fn router_callbacks_have_one_spelling_each() {
        assert_eq!(ModelCallback::RouterMenu.to_data(), "mdl_r");
        assert_eq!(ModelCallback::RouterClear.to_data(), "mdl_rclr");
        assert_eq!(
            ModelCallback::RouterPick { choice: ClassifierChoice::Off }.to_data(),
            "mdl_rs:none"
        );
        assert_eq!(
            ModelCallback::RouterPick {
                choice: ClassifierChoice::Vendor(crate::bot::vendor::Vendor::Claude)
            }
            .to_data(),
            "mdl_rs:claude"
        );
    }

    #[test]
    fn a_router_pick_for_an_unknown_backend_is_not_a_callback() {
        for data in ["mdl_rs:", "mdl_rs:grok", "mdl_rs", "mdl_rx", "mdl_rclr:x", "mdl_r:claude"] {
            assert_eq!(ModelCallback::from_data(data), None, "{data}");
        }
    }

    #[test]
    fn the_older_callbacks_still_parse_next_to_the_router_ones() {
        assert_eq!(ModelCallback::from_data("mdl_c"), Some(ModelCallback::Cancel));
        assert_eq!(ModelCallback::from_data("mdl_up"), Some(ModelCallback::UpdateClis));
        assert_eq!(
            ModelCallback::from_data("mdl_clr:router"),
            Some(ModelCallback::Clear { agent: "router".into() })
        );
        assert_eq!(
            ModelCallback::from_data("mdl_a:r"),
            Some(ModelCallback::PickedAgent { agent: "r".into() })
        );
    }
}
