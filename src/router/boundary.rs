//! Role-based boundary check.
//!
//! Given an `LoadedAgent` (which carries its own `boundary.yaml` contents) and
//! a source role name, decide whether that role may address this agent.
//!
//! Precedence (strict): `cannot_share_with` overrides `allowed_roles`. If a
//! role appears in both, the agent must not respond — `Forbidden`.

use crate::agents::LoadedAgent;

/// Whether the boundary allows this combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryVerdict {
    /// Role is in `allowed_roles` and not in `cannot_share_with`.
    Allowed,
    /// Role is not in `allowed_roles`.
    Denied,
    /// Role is in `cannot_share_with` — agent must not respond to this role,
    /// even if it also appears in `allowed_roles`.
    Forbidden,
}

/// Decide whether `role` may address `agent`.
pub fn check_role(agent: &LoadedAgent, role: &str) -> BoundaryVerdict {
    if agent.boundary.cannot_share_with.iter().any(|r| r == role) {
        return BoundaryVerdict::Forbidden;
    }
    if agent.boundary.allowed_roles.iter().any(|r| r == role) {
        return BoundaryVerdict::Allowed;
    }
    BoundaryVerdict::Denied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::config::BoundarySpec;
    use std::path::PathBuf;

    fn agent(allowed: Vec<&str>, forbidden: Vec<&str>) -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle {
                name: "finance".into(),
                repo_path: PathBuf::from("/tmp/finance"),
            },
            boundary: BoundarySpec {
                allowed_roles: allowed.into_iter().map(String::from).collect(),
                cannot_share_with: forbidden.into_iter().map(String::from).collect(),
                allowed_skills: None,
            },
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    #[test]
    fn allowed_role_passes() {
        let a = agent(vec!["owner"], vec![]);
        assert_eq!(check_role(&a, "owner"), BoundaryVerdict::Allowed);
    }

    #[test]
    fn unlisted_role_denied() {
        let a = agent(vec!["owner"], vec![]);
        assert_eq!(check_role(&a, "stranger"), BoundaryVerdict::Denied);
    }

    #[test]
    fn forbidden_role_blocked() {
        let a = agent(vec!["owner"], vec!["partner"]);
        assert_eq!(check_role(&a, "partner"), BoundaryVerdict::Forbidden);
    }

    #[test]
    fn forbidden_overrides_allowed() {
        let a = agent(vec!["partner"], vec!["partner"]);
        assert_eq!(check_role(&a, "partner"), BoundaryVerdict::Forbidden);
    }
}
