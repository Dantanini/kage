//! Vendor-neutral types for the permission middleware.

use serde::{Deserialize, Serialize};

/// What the system has decided about a (agent, vendor, tool, target) tuple.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Run without asking the admin.
    Allow,
    /// Surface a TG approval prompt — the dispatcher must wait.
    Ask,
    /// Reject without prompting.
    Deny,
}

impl Default for Permission {
    /// Safest default: every previously-unseen action gets a prompt.
    fn default() -> Self {
        Self::Ask
    }
}

/// Vendor-neutral classification of what a model is trying to do. Each
/// dispatcher maps its native tool requests onto one of these variants
/// so the permission store stays runtime-agnostic.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolKind {
    /// Run an OS command.
    Shell {
        /// Pattern used to look up the permission — usually the head
        /// of the command (e.g. `"git"`) or a full command line for
        /// fine-grained rules (e.g. `"git push"`). Match order is
        /// exact first, then prefix, then `"*"` catch-all.
        pattern: String,
    },
    /// Read a file. `path` is normalised to the agent's cwd.
    FileRead {
        /// Absolute or cwd-relative path.
        path: String,
    },
    /// Write or modify a file (includes patch / apply).
    FileWrite {
        /// Absolute or cwd-relative path.
        path: String,
    },
    /// Web search / fetch. `domain` is the resolved hostname, or `"*"`
    /// when the request is open-ended (e.g. semantic search).
    WebSearch {
        /// Hostname (e.g. `"wikipedia.org"`) or `"*"`.
        domain: String,
    },
    /// Catch-all for vendor-specific tools not yet modelled.
    Other {
        /// Sub-kind name (e.g. `"mcp_tool"`, `"git_branch"`).
        subkind: String,
        /// Free-form detail used as the lookup key.
        detail: String,
    },
}

impl ToolKind {
    /// String form used as the inner-map key in [`store::VendorPolicy`].
    /// Stable across versions — changing it would break persisted YAML.
    pub(crate) fn target(&self) -> &str {
        match self {
            ToolKind::Shell { pattern } => pattern,
            ToolKind::FileRead { path } => path,
            ToolKind::FileWrite { path } => path,
            ToolKind::WebSearch { domain } => domain,
            ToolKind::Other { detail, .. } => detail,
        }
    }

    /// Bucket name on disk — matches the YAML key under each vendor.
    pub(crate) fn bucket(&self) -> &'static str {
        match self {
            ToolKind::Shell { .. } => "shell",
            ToolKind::FileRead { .. } => "file_read",
            ToolKind::FileWrite { .. } => "file_write",
            ToolKind::WebSearch { .. } => "web_search",
            ToolKind::Other { .. } => "other",
        }
    }
}

/// One pending request from a dispatcher.
#[derive(Debug, Clone)]
pub struct ToolRequest {
    /// Which agent is asking. Looked up first in agent-specific YAML.
    pub agent: String,
    /// Which dispatcher / model provider produced the call.
    pub vendor: String,
    /// What the model wants to do.
    pub tool: ToolKind,
    /// Human-readable summary for the TG approval prompt.
    pub description: String,
}

/// User's response to a [`Permission::Ask`] prompt. Maps onto codex's
/// `ReviewDecision` variants but stays vendor-neutral so claude /
/// gemini can reuse it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Approve this request only — no policy change.
    AllowOnce,
    /// Approve and persist as Allow for matching future requests.
    AllowAlways,
    /// Deny this request only — model continues.
    DenyOnce,
    /// Deny and persist as Deny for matching future requests.
    DenyAlways,
}

impl Decision {
    /// True iff the model should proceed (Allow*) or back off (Deny*).
    pub fn is_allow(self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowAlways)
    }

    /// True iff this decision should mutate the persisted policy.
    pub fn is_persistent(self) -> bool {
        matches!(self, Self::AllowAlways | Self::DenyAlways)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_default_is_ask() {
        assert_eq!(Permission::default(), Permission::Ask);
    }

    #[test]
    fn permission_yaml_roundtrip() {
        let p = Permission::Allow;
        let s = serde_yaml::to_string(&p).unwrap();
        assert_eq!(s.trim(), "allow");
        let back: Permission = serde_yaml::from_str(&s).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn tool_kind_target_returns_payload() {
        assert_eq!(
            ToolKind::Shell { pattern: "git status".into() }.target(),
            "git status"
        );
        assert_eq!(
            ToolKind::WebSearch { domain: "wikipedia.org".into() }.target(),
            "wikipedia.org"
        );
    }

    #[test]
    fn tool_kind_buckets_are_stable() {
        // These strings are persisted in YAML; changing them silently
        // would break user configs.
        assert_eq!(ToolKind::Shell { pattern: "".into() }.bucket(), "shell");
        assert_eq!(ToolKind::FileRead { path: "".into() }.bucket(), "file_read");
        assert_eq!(ToolKind::FileWrite { path: "".into() }.bucket(), "file_write");
        assert_eq!(ToolKind::WebSearch { domain: "".into() }.bucket(), "web_search");
        assert_eq!(
            ToolKind::Other { subkind: "x".into(), detail: "y".into() }.bucket(),
            "other"
        );
    }

    #[test]
    fn decision_is_allow() {
        assert!(Decision::AllowOnce.is_allow());
        assert!(Decision::AllowAlways.is_allow());
        assert!(!Decision::DenyOnce.is_allow());
        assert!(!Decision::DenyAlways.is_allow());
    }

    #[test]
    fn decision_is_persistent() {
        assert!(!Decision::AllowOnce.is_persistent());
        assert!(Decision::AllowAlways.is_persistent());
        assert!(!Decision::DenyOnce.is_persistent());
        assert!(Decision::DenyAlways.is_persistent());
    }
}
