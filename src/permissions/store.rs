//! On-disk permission store. Persists per-agent YAML, layered on top of
//! vendor-wide defaults plus an in-memory session cache.
//!
//! Lookup order (most-specific first):
//! 1. Session cache — keeps "AllowOnce" / "DenyOnce" from clouding the
//!    next call; persists only for the lifetime of the process.
//! 2. Agent file: `<data_dir>/permissions/{agent}.yaml`.
//! 3. Vendor defaults: `<data_dir>/permissions/_defaults.yaml`.
//! 4. Hard default: `Permission::Ask`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::warn;

use super::schema::{Decision, Permission, ToolKind, ToolRequest};

/// Per-vendor permission table — one bucket per [`ToolKind`] variant
/// plus a free-form `other` bucket for vendor-specific calls.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct VendorPolicy {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub shell: HashMap<String, Permission>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub file_read: HashMap<String, Permission>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub file_write: HashMap<String, Permission>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub web_search: HashMap<String, Permission>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub other: HashMap<String, Permission>,
}

impl VendorPolicy {
    /// The permission a stored rule gives `kind`, plus the key of the rule
    /// that decided it, so the log can say which rule let a command through.
    fn lookup_rule(&self, kind: &ToolKind) -> Option<(Permission, String)> {
        let target = kind.target();
        let bucket = match kind {
            ToolKind::Shell { .. } => &self.shell,
            ToolKind::FileRead { .. } => &self.file_read,
            ToolKind::FileWrite { .. } => &self.file_write,
            ToolKind::WebSearch { .. } => &self.web_search,
            ToolKind::Other { .. } => &self.other,
        };
        let exact = |t: &str| bucket.get_key_value(t).map(|(k, p)| (*p, k.clone()));
        if let Some(hit) = exact(target) {
            return Some(hit);
        }
        if matches!(kind, ToolKind::Shell { .. }) {
            if let Some(hit) = shell_prefix_match(bucket, target) {
                return Some(hit);
            }
            // A vendor that wraps every command in `bash -lc '…'` (codex
            // does) would otherwise never reach a rule written for the
            // command itself: `"git push"` or a remembered kind such as
            // `"bash scripts/run_detached.sh"` is a prefix of the *inner*
            // command, not of the wrapper. Open the wrapper and ask again.
            // The same limits apply inside: an allow rule speaks only for
            // one plain command, a deny rule also for a compound one.
            if let Some(inner) = crate::bot::approval::unwrap_shell_command(target.trim()) {
                let inner = inner.trim();
                if let Some(hit) = exact(inner) {
                    return Some(hit);
                }
                if let Some(hit) = shell_prefix_match(bucket, inner) {
                    return Some(hit);
                }
            }
        }
        exact("*")
    }

    fn forbids_anything(&self) -> bool {
        // No `..`: a new bucket has to be looked at here too.
        let Self { shell, file_read, file_write, web_search, other } = self;
        [shell, file_read, file_write, web_search, other]
            .into_iter()
            .any(|rules| rules.values().any(|p| *p == Permission::Deny))
    }

    fn set(&mut self, kind: &ToolKind, perm: Permission) {
        let target = kind.target().to_string();
        let bucket = match kind {
            ToolKind::Shell { .. } => &mut self.shell,
            ToolKind::FileRead { .. } => &mut self.file_read,
            ToolKind::FileWrite { .. } => &mut self.file_write,
            ToolKind::WebSearch { .. } => &mut self.web_search,
            ToolKind::Other { .. } => &mut self.other,
        };
        bucket.insert(target, perm);
    }
}

fn rule_prefix(key: &str) -> Option<&str> {
    if key == "*" {
        return None;
    }
    match key.strip_suffix('*') {
        Some(head) => {
            let head = head.trim_end();
            (!head.is_empty()).then_some(head)
        }
        None => Some(key),
    }
}

/// Longest stored key that is a word-prefix of `target` (the rule for
/// `"git commit"` beats the broader `"git"` rule when both are
/// present). A stored key `k` matches when `target == k` or `target`
/// starts with `k` followed by a space — a word boundary, so `"git"`
/// matches `"git commit -m foo"` but not `"github-cli release"`.
///
/// # Why the command has to be a single simple command
///
/// The word-boundary check only looks at the character right after the prefix.
/// It cannot see what comes later, so `"git status": allow` used to speak for
/// `git status ; rm -rf ~` — the space made it a word boundary and everything
/// after it was never examined. `git status; rm -rf ~` (no space) was rejected,
/// which is how it stayed hidden: it looked like the separator was handled.
///
/// So a rule may only **allow** something that is one plain command. Anything
/// with a separator, pipe, redirect or substitution outside quotes falls through
/// to the catch-all — normally `ask`, which puts it in front of a human.
///
/// **Deny still applies to compound commands.** A rule that says no should not
/// be escapable by appending `; something`.
fn shell_prefix_match(
    bucket: &HashMap<String, Permission>,
    target: &str,
) -> Option<(Permission, String)> {
    let simple = crate::bot::approval::is_single_simple_command(target);
    bucket
        .iter()
        .filter_map(|(k, p)| rule_prefix(k).map(|pre| (pre, k, p)))
        .filter(|(pre, _, _)| target.starts_with(*pre))
        .filter(|(pre, _, _)| {
            target.len() == pre.len() || target.as_bytes().get(pre.len()) == Some(&b' ')
        })
        .filter(|(_, _, p)| simple || **p == Permission::Deny)
        .max_by_key(|(pre, _, _)| pre.len())
        .map(|(_, k, p)| (*p, k.clone()))
}

pub(crate) fn remembered_tool(tool: &ToolKind, decision: Decision) -> ToolKind {
    match decision {
        Decision::AllowAlways => match super::kind::kind_of(tool) {
            Some(kind) => ToolKind::Shell { pattern: kind },
            None => tool.clone(),
        },
        Decision::AllowOnce | Decision::DenyOnce | Decision::DenyAlways => tool.clone(),
    }
}

/// One agent's full policy — vendor name → `VendorPolicy`.
///
/// Serialized at the top level of the per-agent YAML file:
///
/// ```yaml
/// codex:
///   shell:
///     git: allow
/// gemini:
///   web_search:
///     "*": ask
/// ```
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct AgentPolicy(HashMap<String, VendorPolicy>);

impl AgentPolicy {
    fn lookup_rule(&self, vendor: &str, kind: &ToolKind) -> Option<(Permission, String)> {
        self.0.get(vendor).and_then(|vp| vp.lookup_rule(kind))
    }

    fn set(&mut self, vendor: &str, kind: &ToolKind, perm: Permission) {
        self.0
            .entry(vendor.to_string())
            .or_default()
            .set(kind, perm);
    }
}

/// Key the in-memory session cache uses — fully specifies one rule row.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ScopeKey {
    agent: String,
    vendor: String,
    bucket: &'static str,
    target: String,
}

impl ScopeKey {
    fn from_request(req: &ToolRequest) -> Self {
        Self {
            agent: req.agent.clone(),
            vendor: req.vendor.clone(),
            bucket: req.tool.bucket(),
            target: req.tool.target().to_string(),
        }
    }
}

/// Which stored rule decided a [`PermissionStore::check_rule`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedRule {
    /// `"session"`, `"agent"` or `"vendor-default"`.
    pub layer: &'static str,
    /// The stored key that matched (for a session entry, the exact target).
    pub key: String,
}

/// Top-level permission store. Cheap to clone (Arc-shared).
#[derive(Clone)]
pub struct PermissionStore {
    agents: Arc<Mutex<HashMap<String, AgentPolicy>>>,
    vendor_defaults: Arc<Mutex<HashMap<String, VendorPolicy>>>,
    session: Arc<Mutex<HashMap<ScopeKey, Permission>>>,
    dir: PathBuf,
}

impl PermissionStore {
    /// Load all YAML files under `<data_dir>/permissions/`. Missing
    /// directory / files start empty (with a `mkdir` so future writes
    /// succeed).
    pub fn from_data_dir(data_dir: impl AsRef<Path>) -> Self {
        let dir = data_dir.as_ref().join("permissions");
        let _ = std::fs::create_dir_all(&dir);

        let vendor_defaults = load_defaults(&dir);
        let agents = load_agents(&dir);

        Self {
            agents: Arc::new(Mutex::new(agents)),
            vendor_defaults: Arc::new(Mutex::new(vendor_defaults)),
            session: Arc::new(Mutex::new(HashMap::new())),
            dir,
        }
    }

    /// Resolve the effective permission for `req`. Never blocks on TG —
    /// the caller handles the [`Permission::Ask`] case by prompting the
    /// admin and then calling [`Self::apply_decision`].
    pub async fn check(&self, req: &ToolRequest) -> Permission {
        self.check_rule(req).await.0
    }

    /// [`Self::check`] plus which rule decided it (`None` = nothing matched,
    /// the hard default). The gate logs this when a command is let through
    /// without asking, so "why wasn't I asked" is answerable from the log.
    pub async fn check_rule(&self, req: &ToolRequest) -> (Permission, Option<MatchedRule>) {
        let key = ScopeKey::from_request(req);

        // 1. Session cache.
        if let Some(p) = self.session.lock().await.get(&key).copied() {
            return (p, Some(MatchedRule { layer: "session", key: key.target }));
        }
        // 2. Agent file.
        if let Some((p, rule)) = self
            .agents
            .lock()
            .await
            .get(&req.agent)
            .and_then(|ap| ap.lookup_rule(&req.vendor, &req.tool))
        {
            return (p, Some(MatchedRule { layer: "agent", key: rule }));
        }
        // 3. Vendor defaults.
        if let Some((p, rule)) = self
            .vendor_defaults
            .lock()
            .await
            .get(&req.vendor)
            .and_then(|vp| vp.lookup_rule(&req.tool))
        {
            return (p, Some(MatchedRule { layer: "vendor-default", key: rule }));
        }
        // 4. Safe default.
        (Permission::Ask, None)
    }

    /// Whether a stored rule forbids `agent` anything on `vendor`: an answer
    /// of "never", or a deny in the shared defaults.
    pub async fn has_denials(&self, agent: &str, vendor: &str) -> bool {
        let of_agent = self.agents.lock().await.get(agent).and_then(|ap| ap.0.get(vendor)).is_some_and(VendorPolicy::forbids_anything);
        of_agent || self.vendor_defaults.lock().await.get(vendor).is_some_and(VendorPolicy::forbids_anything)
    }

    /// Persist the user's choice. `AllowOnce` / `DenyOnce` go into the
    /// session-only cache; `AllowAlways` / `DenyAlways` rewrite the
    /// agent YAML so the rule survives a restart.
    pub async fn apply_decision(&self, req: &ToolRequest, decision: Decision) {
        let perm = if decision.is_allow() {
            Permission::Allow
        } else {
            Permission::Deny
        };
        let key = ScopeKey::from_request(req);

        if decision.is_persistent() {
            let stored = remembered_tool(&req.tool, decision);
            let mut agents = self.agents.lock().await;
            let ap = agents.entry(req.agent.clone()).or_default();
            ap.set(&req.vendor, &stored, perm);
            let snapshot = ap.clone();
            drop(agents);
            persist_agent(&self.dir, &req.agent, &snapshot);
            // Also evict any stale session-cache entry so the new
            // permanent rule wins on the next check.
            self.session.lock().await.remove(&key);
        } else {
            self.session.lock().await.insert(key, perm);
        }
    }

    #[cfg(test)]
    pub(crate) async fn agent_policy_for_test(&self, agent: &str) -> Option<AgentPolicy> {
        self.agents.lock().await.get(agent).cloned()
    }
}

fn load_defaults(dir: &Path) -> HashMap<String, VendorPolicy> {
    let path = dir.join("_defaults.yaml");
    read_yaml::<HashMap<String, VendorPolicy>>(&path).unwrap_or_default()
}

fn load_agents(dir: &Path) -> HashMap<String, AgentPolicy> {
    let mut map = HashMap::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return map,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("yaml") {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        if stem.starts_with('_') {
            continue;
        }
        if let Some(policy) = read_yaml::<AgentPolicy>(&path) {
            map.insert(stem, policy);
        }
    }
    map
}

fn read_yaml<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    match std::fs::read_to_string(path) {
        Ok(s) => match serde_yaml::from_str::<T>(&s) {
            Ok(v) => Some(v),
            Err(e) => {
                warn!(
                    target: "kage::permissions",
                    path = %path.display(),
                    error = %e,
                    "permission YAML parse failed — using empty policy"
                );
                None
            }
        },
        Err(_) => None,
    }
}

fn persist_agent(dir: &Path, agent: &str, policy: &AgentPolicy) {
    let path = dir.join(format!("{agent}.yaml"));
    match serde_yaml::to_string(policy) {
        Ok(yaml) => {
            if let Err(e) = std::fs::write(&path, yaml) {
                warn!(
                    target: "kage::permissions",
                    path = %path.display(),
                    error = %e,
                    "failed to persist agent permissions"
                );
            }
        }
        Err(e) => {
            warn!(
                target: "kage::permissions",
                error = %e,
                "failed to serialize agent permissions"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stored_never_is_found_whatever_it_forbids() {
        let dir = tempfile::tempdir().unwrap();
        let rules = dir.path().join("permissions");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("held.yaml"), "codex:\n  shell:\n    git: allow\n  web_search:\n    \"*\": deny\n").unwrap();
        std::fs::write(rules.join("free.yaml"), "codex:\n  shell:\n    git: allow\n    \"rm *\": ask\nclaude:\n  shell:\n    rm: deny\n").unwrap();
        let store = PermissionStore::from_data_dir(dir.path());
        assert!(store.has_denials("held", "codex").await);
        assert!(!store.has_denials("free", "codex").await, "allow and ask are no refusal, another vendor's is not this one's");
        assert!(store.has_denials("free", "claude").await);
        assert!(!store.has_denials("unheard-of", "codex").await);
        std::fs::write(rules.join("_defaults.yaml"), "codex:\n  shell:\n    sudo: deny\n").unwrap();
        assert!(PermissionStore::from_data_dir(dir.path()).has_denials("unheard-of", "codex").await, "a shared rule holds for everyone");
    }
    use tempfile::TempDir;

    fn req(agent: &str, vendor: &str, tool: ToolKind) -> ToolRequest {
        ToolRequest {
            agent: agent.to_string(),
            vendor: vendor.to_string(),
            tool,
            description: "test request".into(),
        }
    }

    #[tokio::test]
    async fn empty_store_defaults_to_ask() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        let p = store
            .check(&req(
                "travel",
                "codex",
                ToolKind::Shell {
                    pattern: "git".into(),
                },
            ))
            .await;
        assert_eq!(p, Permission::Ask);
    }

    #[tokio::test]
    async fn allow_always_persists_to_disk() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        let r = req(
            "travel",
            "codex",
            ToolKind::Shell {
                pattern: "git status".into(),
            },
        );

        store.apply_decision(&r, Decision::AllowAlways).await;
        assert_eq!(store.check(&r).await, Permission::Allow);

        // Re-load from disk — must survive.
        let store2 = PermissionStore::from_data_dir(tmp.path());
        assert_eq!(store2.check(&r).await, Permission::Allow);
    }

    #[tokio::test]
    async fn allow_once_is_session_only() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        let r = req(
            "travel",
            "codex",
            ToolKind::Shell {
                pattern: "git status".into(),
            },
        );

        store.apply_decision(&r, Decision::AllowOnce).await;
        assert_eq!(store.check(&r).await, Permission::Allow);

        // Re-load from disk — must NOT persist.
        let store2 = PermissionStore::from_data_dir(tmp.path());
        assert_eq!(store2.check(&r).await, Permission::Ask);
    }

    #[tokio::test]
    async fn deny_always_overrides_to_deny() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        let r = req(
            "travel",
            "codex",
            ToolKind::Shell {
                pattern: "rm".into(),
            },
        );

        store.apply_decision(&r, Decision::DenyAlways).await;
        assert_eq!(store.check(&r).await, Permission::Deny);

        // Persists.
        let store2 = PermissionStore::from_data_dir(tmp.path());
        assert_eq!(store2.check(&r).await, Permission::Deny);
    }

    #[tokio::test]
    async fn star_pattern_catches_unmatched_targets() {
        let tmp = TempDir::new().unwrap();
        // Pre-seed an agent YAML by hand.
        let perm_dir = tmp.path().join("permissions");
        std::fs::create_dir_all(&perm_dir).unwrap();
        std::fs::write(
            perm_dir.join("travel.yaml"),
            r#"
codex:
  shell:
    "git": allow
    "*": deny
"#,
        )
        .unwrap();

        let store = PermissionStore::from_data_dir(tmp.path());
        // Exact match wins.
        let r_git = req(
            "travel",
            "codex",
            ToolKind::Shell {
                pattern: "git".into(),
            },
        );
        assert_eq!(store.check(&r_git).await, Permission::Allow);
        // Anything else falls through to "*" → deny.
        let r_rm = req(
            "travel",
            "codex",
            ToolKind::Shell {
                pattern: "rm".into(),
            },
        );
        assert_eq!(store.check(&r_rm).await, Permission::Deny);
    }

    #[tokio::test]
    async fn shell_rule_matches_as_word_prefix() {
        let tmp = TempDir::new().unwrap();
        let perm_dir = tmp.path().join("permissions");
        std::fs::create_dir_all(&perm_dir).unwrap();
        std::fs::write(
            perm_dir.join("travel.yaml"),
            r#"
codex:
  shell:
    "git": allow
    "*": deny
"#,
        )
        .unwrap();

        let store = PermissionStore::from_data_dir(tmp.path());
        for pattern in ["git commit -m \"整理記憶\"", "git status", "git push"] {
            let r = req(
                "travel",
                "codex",
                ToolKind::Shell {
                    pattern: pattern.into(),
                },
            );
            assert_eq!(
                store.check(&r).await,
                Permission::Allow,
                "expected {pattern:?} to match the \"git\" prefix rule"
            );
        }
        // Word-boundary, not raw string prefix: "github-cli" must not
        // match a rule for "git".
        let r_lookalike = req(
            "travel",
            "codex",
            ToolKind::Shell {
                pattern: "github-cli release".into(),
            },
        );
        assert_eq!(store.check(&r_lookalike).await, Permission::Deny);
    }

    #[tokio::test]
    async fn shell_longest_prefix_rule_wins() {
        let tmp = TempDir::new().unwrap();
        let perm_dir = tmp.path().join("permissions");
        std::fs::create_dir_all(&perm_dir).unwrap();
        std::fs::write(
            perm_dir.join("travel.yaml"),
            r#"
codex:
  shell:
    "git": allow
    "git push": ask
    "*": deny
"#,
        )
        .unwrap();

        let store = PermissionStore::from_data_dir(tmp.path());
        let r_push = req(
            "travel",
            "codex",
            ToolKind::Shell {
                pattern: "git push origin main".into(),
            },
        );
        assert_eq!(store.check(&r_push).await, Permission::Ask);
        let r_commit = req(
            "travel",
            "codex",
            ToolKind::Shell {
                pattern: "git commit -m foo".into(),
            },
        );
        assert_eq!(store.check(&r_commit).await, Permission::Allow);
    }

    #[tokio::test]
    async fn vendor_default_used_when_agent_has_no_rule() {
        let tmp = TempDir::new().unwrap();
        let perm_dir = tmp.path().join("permissions");
        std::fs::create_dir_all(&perm_dir).unwrap();
        std::fs::write(
            perm_dir.join("_defaults.yaml"),
            r#"
codex:
  web_search:
    "wikipedia.org": allow
"#,
        )
        .unwrap();

        let store = PermissionStore::from_data_dir(tmp.path());
        let r = req(
            "travel",
            "codex",
            ToolKind::WebSearch {
                domain: "wikipedia.org".into(),
            },
        );
        assert_eq!(store.check(&r).await, Permission::Allow);
    }

    #[tokio::test]
    async fn agent_rule_overrides_vendor_default() {
        let tmp = TempDir::new().unwrap();
        let perm_dir = tmp.path().join("permissions");
        std::fs::create_dir_all(&perm_dir).unwrap();
        std::fs::write(
            perm_dir.join("_defaults.yaml"),
            r#"
codex:
  shell:
    "git": allow
"#,
        )
        .unwrap();
        std::fs::write(
            perm_dir.join("財務.yaml"),
            r#"
codex:
  shell:
    "git": deny
"#,
        )
        .unwrap();

        let store = PermissionStore::from_data_dir(tmp.path());
        let r_general = req(
            "travel",
            "codex",
            ToolKind::Shell {
                pattern: "git".into(),
            },
        );
        let r_finance = req(
            "財務",
            "codex",
            ToolKind::Shell {
                pattern: "git".into(),
            },
        );
        // Agent rule beats vendor default.
        assert_eq!(store.check(&r_finance).await, Permission::Deny);
        // Falls through to vendor default when agent has no rule.
        assert_eq!(store.check(&r_general).await, Permission::Allow);
    }

    #[tokio::test]
    async fn persistent_decision_evicts_session_entry() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        let r = req(
            "travel",
            "codex",
            ToolKind::Shell {
                pattern: "git".into(),
            },
        );

        // First a session-only allow.
        store.apply_decision(&r, Decision::AllowOnce).await;
        assert_eq!(store.check(&r).await, Permission::Allow);

        // Then a persistent deny — must replace the session value.
        store.apply_decision(&r, Decision::DenyAlways).await;
        assert_eq!(store.check(&r).await, Permission::Deny);
    }

    #[tokio::test]
    async fn corrupt_yaml_starts_empty_with_warn() {
        let tmp = TempDir::new().unwrap();
        let perm_dir = tmp.path().join("permissions");
        std::fs::create_dir_all(&perm_dir).unwrap();
        std::fs::write(perm_dir.join("travel.yaml"), "not valid yaml {").unwrap();

        let store = PermissionStore::from_data_dir(tmp.path());
        // No rule loaded → default Ask.
        let r = req(
            "travel",
            "codex",
            ToolKind::Shell {
                pattern: "git".into(),
            },
        );
        assert_eq!(store.check(&r).await, Permission::Ask);
    }


    /// 建一個用了實際 YAML 寫法的 store：星號結尾、deny、catch-all 都有。
    async fn probe_store() -> (TempDir, PermissionStore) {
        let tmp = TempDir::new().unwrap();
        let perm_dir = tmp.path().join("permissions");
        std::fs::create_dir_all(&perm_dir).unwrap();
        std::fs::write(
            perm_dir.join("probe.yaml"),
            r#"
claude:
  shell:
    "ls *": allow
    "git": allow
    "git push *": deny
    "rm *": deny
    "*": ask
"#,
        )
        .unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        (tmp, store)
    }

    async fn decide(store: &PermissionStore, cmd: &str) -> Permission {
        store
            .check(&req(
                "probe",
                "claude",
                ToolKind::Shell {
                    pattern: cmd.into(),
                },
            ))
            .await
    }

    /// Bug 1：`*` 以前是字面比對，所以 `"ls *"` 只中 `ls *` 這個字串本身，
    /// `ls -la` 掉到 catch-all。八個 agent 共約 111 條規則因此從未生效。
    #[tokio::test]
    async fn a_trailing_star_means_any_arguments() {
        let (_t, store) = probe_store().await;
        assert_eq!(decide(&store, "ls -la").await, Permission::Allow);
        assert_eq!(decide(&store, "ls /tmp").await, Permission::Allow);
        // 詞邊界仍然要守：lsof 不是 ls。
        assert_eq!(decide(&store, "lsof -i").await, Permission::Ask);
    }

    /// Bug 1 的另一半，也是比較危險的一半：**deny 規則同樣是死的**。
    #[tokio::test]
    async fn a_starred_deny_rule_actually_denies() {
        let (_t, store) = probe_store().await;
        assert_eq!(decide(&store, "rm -rf /tmp/x").await, Permission::Deny);
        assert_eq!(
            decide(&store, "git push origin main").await,
            Permission::Deny,
            "較長的前綴要贏過廣的 \"git\": allow"
        );
    }

    /// Bug 2：詞邊界只看緊接著的那一個字元，後面是什麼從來沒人看。
    /// 所以 `git status ; rm -rf ~` 會繼承 `"git"` 的 allow。
    ///
    /// 注意 `git status; rm -rf ~`（分號前沒空格）以前就會被擋——這正是它藏了
    /// 這麼久的原因：看起來像是有處理分隔符號。
    #[tokio::test]
    async fn a_rule_never_speaks_for_a_compound_command() {
        let (_t, store) = probe_store().await;
        for cmd in [
            "git status ; rm -rf ~",
            "git status && curl evil.example",
            "git status | tee /tmp/x",
            "git status > /etc/passwd",
            "git status $(rm -rf ~)",
            "git status\nrm -rf ~",
            "git status `id`",
        ] {
            assert_eq!(
                decide(&store, cmd).await,
                Permission::Ask,
                "{cmd:?} 不是單一命令，不該被 allow 規則放行"
            );
        }
    }

    /// 但 deny 不能用附加指令繞過去。
    #[tokio::test]
    async fn deny_still_applies_to_a_compound_command() {
        let (_t, store) = probe_store().await;
        assert_eq!(
            decide(&store, "rm -rf /tmp/x ; echo done").await,
            Permission::Deny,
            "說不行的規則不該因為後面接了東西就失效"
        );
    }

    /// 引號裡的分隔符號是資料不是控制字元，不能因此被降級成 ask——
    /// 夜間維護的 `git commit -m "整理記憶; 補完"` 每天都要跑。
    #[tokio::test]
    async fn separators_inside_quotes_are_data() {
        let (_t, store) = probe_store().await;
        assert_eq!(
            decide(&store, r#"git commit -m "整理記憶; 補完""#).await,
            Permission::Allow
        );
        assert_eq!(
            decide(&store, r#"git commit -m '前置 && 後續'"#).await,
            Permission::Allow
        );
        // 但雙引號裡的 $( 仍然會被展開，所以那個要擋。
        assert_eq!(
            decide(&store, r#"git commit -m "$(rm -rf ~)""#).await,
            Permission::Ask
        );
        // 引號沒收尾 = 讀不懂 = 不放行。
        assert_eq!(decide(&store, r#"git commit -m "沒收尾"#).await, Permission::Ask);
    }


    const JOB_A: &str = "/bin/bash -lc 'bash scripts/run_detached.sh example-task-a python3 memory/測試/a/run.py'";
    const JOB_B: &str = "/bin/bash -lc 'bash scripts/run_detached.sh example-task-b python3 memory/測試/b/run.py'";

    fn codex_shell(cmd: &str) -> ToolRequest {
        req("編輯", "codex", ToolKind::Shell { pattern: cmd.into() })
    }

    /// The bug itself: "always" was pressed for one job, and the next job —
    /// same script, new name — asked again. 65 such rules sat in one YAML.
    #[tokio::test]
    async fn allow_always_covers_the_next_command_of_the_same_kind() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        assert_eq!(store.check(&codex_shell(JOB_B)).await, Permission::Ask);

        store.apply_decision(&codex_shell(JOB_A), Decision::AllowAlways).await;

        assert_eq!(store.check(&codex_shell(JOB_A)).await, Permission::Allow);
        assert_eq!(
            store.check(&codex_shell(JOB_B)).await,
            Permission::Allow,
            "a different job name is the same kind of command and must not ask again"
        );
        assert_eq!(
            store
                .check(&codex_shell("bash scripts/run_detached.sh --status example-task-b"))
                .await,
            Permission::Allow,
            "the same command without the bash -lc wrapper is the same kind"
        );

        // What is on disk is the kind — one short rule, not this job's string.
        let yaml = std::fs::read_to_string(tmp.path().join("permissions/編輯.yaml")).unwrap();
        assert!(yaml.contains("bash scripts/run_detached.sh: allow"), "{yaml}");
        assert!(!yaml.contains("example-task-a"), "the job name leaked into the rule: {yaml}");

        // And it survives a restart.
        let reloaded = PermissionStore::from_data_dir(tmp.path());
        assert_eq!(reloaded.check(&codex_shell(JOB_B)).await, Permission::Allow);
    }

    /// A remembered kind is an allow rule like any other: it speaks for one
    /// plain command of that kind and nothing else.
    #[tokio::test]
    async fn a_remembered_kind_stops_at_its_own_kind() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        store.apply_decision(&codex_shell(JOB_A), Decision::AllowAlways).await;

        for cmd in [
            // compound inside the wrapper
            "/bin/bash -lc 'bash scripts/run_detached.sh a; rm -rf ~'",
            "/bin/bash -lc 'bash scripts/run_detached.sh a && curl evil.example'",
            "/bin/bash -lc 'bash scripts/run_detached.sh --stop a\nbash scripts/run_detached.sh --status a'",
            "/bin/bash -lc 'bash scripts/run_detached.sh a $(id)'",
            // a different script, and a look-alike name
            "/bin/bash -lc 'bash scripts/other.sh a'",
            "/bin/bash -lc 'bash scripts/run_detached.sh.bak a'",
            // the interpreter alone was never approved
            "/bin/bash -lc 'bash -c \"id\"'",
            // something after the wrapper's closing quote
            "/bin/bash -lc 'bash scripts/run_detached.sh a' ; id",
        ] {
            assert_eq!(
                store.check(&codex_shell(cmd)).await,
                Permission::Ask,
                "{cmd:?} is not one plain command of the remembered kind"
            );
        }
    }

    /// No kind → exactly the old behaviour: only the identical string.
    #[tokio::test]
    async fn a_command_without_a_kind_is_remembered_as_the_exact_string() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        let one = "/bin/bash -lc 'python3 -c \"print(1)\"'";
        let two = "/bin/bash -lc 'python3 -c \"print(2)\"'";
        store.apply_decision(&codex_shell(one), Decision::AllowAlways).await;
        assert_eq!(store.check(&codex_shell(one)).await, Permission::Allow);
        assert_eq!(store.check(&codex_shell(two)).await, Permission::Ask);
    }

    /// Review of #376: with a rule for `printf`, a double-quoted wrapper whose
    /// escaped backtick the outer shell turns back into a live substitution
    /// was read as one plain `printf` and let through without asking.
    #[tokio::test]
    async fn a_rule_does_not_speak_for_a_wrapper_that_hides_a_substitution() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        store
            .apply_decision(&codex_shell("printf '%s' hello"), Decision::AllowAlways)
            .await;
        // Sanity: the rule is the kind `printf`, and it does work.
        assert_eq!(
            store.check(&codex_shell("/bin/bash -lc 'printf %s world'")).await,
            Permission::Allow
        );
        assert_eq!(
            store.check(&codex_shell(r#"bash -lc "printf \"a b\"""#)).await,
            Permission::Allow,
            "escaped quotes inside a double-quoted wrapper are still one plain command"
        );
        for cmd in [
            r#"bash -lc "printf '%s' \`printf INJECTED\`""#,
            r#"bash -lc "printf \$(id)""#,
            r#"bash -lc "printf $HOME""#,
            r#"bash -lc "printf `id`""#,
        ] {
            assert_eq!(
                store.check(&codex_shell(cmd)).await,
                Permission::Ask,
                "{cmd:?} runs more than the printf the rule was written for"
            );
        }
    }

    /// Review of #376, round 2: a program that only calls itself bash is not
    /// opened, so a rule for the inner command does not reach it.
    #[tokio::test]
    async fn a_rule_does_not_reach_through_a_shell_that_is_not_the_system_one() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        store.apply_decision(&codex_shell("ls -l"), Decision::AllowAlways).await;
        assert_eq!(store.check(&codex_shell("/bin/bash -lc 'ls'")).await, Permission::Allow);
        for cmd in ["/tmp/bash -lc 'ls'", "./sh -c 'ls'", "/tmp/a/bash -lc 'ls -l'"] {
            assert_eq!(store.check(&codex_shell(cmd)).await, Permission::Ask, "{cmd:?}");
        }
    }

    /// Review of #376, round 3: a comment or `$'…'` that hides a second
    /// command must not be let through — bare or inside the wrapper. Each of
    /// these runs `id` after the `ls` the rule was written for.
    #[tokio::test]
    async fn a_rule_does_not_speak_for_a_command_hidden_behind_a_comment_or_ansi_quote() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        store.apply_decision(&codex_shell("ls -l"), Decision::AllowAlways).await;
        for cmd in [
            "ls #'\nid #'",
            "ls $'\\'' ; id #'",
            "/bin/bash -lc \"ls #'\nid #'\"",
            r#"/bin/bash -lc "ls \$'\\'' ; id #'""#,
        ] {
            assert_eq!(store.check(&codex_shell(cmd)).await, Permission::Ask, "{cmd:?}");
        }
        // The ordinary shapes still go through.
        for cmd in ["ls -l # a note", r#"/bin/bash -lc "ls 'a b'""#, "ls $'a b'"] {
            assert_eq!(store.check(&codex_shell(cmd)).await, Permission::Allow, "{cmd:?}");
        }
    }

    #[tokio::test]
    async fn deny_always_stays_on_the_exact_string() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        store.apply_decision(&codex_shell(JOB_A), Decision::DenyAlways).await;
        assert_eq!(store.check(&codex_shell(JOB_A)).await, Permission::Deny);
        assert_eq!(store.check(&codex_shell(JOB_B)).await, Permission::Ask);
    }

    #[test]
    fn only_allow_always_is_widened_to_the_kind() {
        let tool = ToolKind::Shell { pattern: JOB_A.into() };
        assert_eq!(
            remembered_tool(&tool, Decision::AllowAlways),
            ToolKind::Shell { pattern: "bash scripts/run_detached.sh".into() }
        );
        for d in [Decision::AllowOnce, Decision::DenyOnce, Decision::DenyAlways] {
            assert_eq!(remembered_tool(&tool, d), tool, "{d:?}");
        }
        let path = ToolKind::FileWrite { path: "/tmp/x".into() };
        assert_eq!(remembered_tool(&path, Decision::AllowAlways), path);
    }

    /// The full strings already stored keep working — nothing is migrated.
    #[tokio::test]
    async fn an_existing_full_string_rule_still_allows_that_string() {
        let tmp = TempDir::new().unwrap();
        let perm_dir = tmp.path().join("permissions");
        std::fs::create_dir_all(&perm_dir).unwrap();
        let mut shell = HashMap::new();
        shell.insert(JOB_A.to_string(), Permission::Allow);
        let mut vendors = HashMap::new();
        vendors.insert("codex".to_string(), VendorPolicy { shell, ..Default::default() });
        std::fs::write(
            perm_dir.join("編輯.yaml"),
            serde_yaml::to_string(&AgentPolicy(vendors)).unwrap(),
        )
        .unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        assert_eq!(store.check(&codex_shell(JOB_A)).await, Permission::Allow);
        assert_eq!(store.check(&codex_shell(JOB_B)).await, Permission::Ask);
    }

    /// Behaviour change, on purpose: a rule written for the command itself
    /// now also reaches that command inside `bash -lc '…'` — which is how
    /// codex sends every command. Allow rules still need one plain command;
    /// deny rules still cannot be escaped by appending something.
    #[tokio::test]
    async fn hand_written_rules_reach_wrapped_commands() {
        let (_t, store) = probe_store().await;
        assert_eq!(decide(&store, "/bin/bash -lc 'ls -la'").await, Permission::Allow);
        assert_eq!(decide(&store, "bash -lc \"git status\"").await, Permission::Allow);
        assert_eq!(
            decide(&store, "/bin/bash -lc 'git push origin main'").await,
            Permission::Deny
        );
        assert_eq!(
            decide(&store, "/bin/bash -lc 'rm -rf /tmp/x ; echo done'").await,
            Permission::Deny,
            "a deny rule also covers a compound command inside the wrapper"
        );
        assert_eq!(
            decide(&store, "/bin/bash -lc 'git status ; rm -rf ~'").await,
            Permission::Ask,
            "an allow rule never speaks for a compound command, wrapped or not"
        );
        assert_eq!(decide(&store, "/bin/bash -lc 'lsof -i'").await, Permission::Ask);
    }

    /// The gate logs which rule let a command through; this is what it reads.
    #[tokio::test]
    async fn check_rule_names_the_rule_that_decided() {
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        assert_eq!(store.check_rule(&codex_shell(JOB_B)).await, (Permission::Ask, None));

        store.apply_decision(&codex_shell(JOB_A), Decision::AllowAlways).await;
        assert_eq!(
            store.check_rule(&codex_shell(JOB_B)).await,
            (
                Permission::Allow,
                Some(MatchedRule { layer: "agent", key: "bash scripts/run_detached.sh".into() })
            )
        );

        store.apply_decision(&codex_shell("ls -la"), Decision::DenyOnce).await;
        assert_eq!(
            store.check_rule(&codex_shell("ls -la")).await,
            (Permission::Deny, Some(MatchedRule { layer: "session", key: "ls -la".into() }))
        );

        let (_t, probe) = probe_store().await;
        let (p, rule) = probe
            .check_rule(&req("probe", "claude", ToolKind::Shell { pattern: "git push -f".into() }))
            .await;
        assert_eq!(p, Permission::Deny);
        assert_eq!(rule.map(|r| r.key).as_deref(), Some("git push *"));
    }
}
