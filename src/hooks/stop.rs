//! Stop hook — fires when an agent session ends. Carries no logic of its own;
//! consumers register a [`super::Hook`] on the registry and fire it via:
//!
//! ```ignore
//! registry.fire_all(&HookContext::new(Some("finance".into()), HookTrigger::Stop));
//! ```
//!
//! The Agent SDK calls into this from its Stop event handler (R13+).

use chrono::Utc;

use super::{HookContext, HookRegistry, HookTrigger};

/// Convenience helper — fires every registered hook with `HookTrigger::Stop`
/// for the given agent. Use directly from the Agent SDK's Stop handler.
pub fn fire_stop(registry: &HookRegistry, agent_name: impl Into<String>) {
    let ctx = HookContext {
        agent_name: Some(agent_name.into()),
        trigger: HookTrigger::Stop,
        timestamp: Utc::now(),
    };
    registry.fire_all(&ctx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::RecordingHook;
    use std::sync::Arc;

    #[test]
    fn fire_stop_invokes_registered_hook_with_correct_trigger() {
        let registry = HookRegistry::new();
        let h = Arc::new(RecordingHook::new("flush"));
        registry.register(h.clone());

        fire_stop(&registry, "finance");

        let entries = h.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].agent_name.as_deref(), Some("finance"));
        assert!(matches!(entries[0].trigger, HookTrigger::Stop));
    }
}
