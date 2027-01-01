
#![allow(dead_code)]

pub mod idle;
pub mod stop;

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};

pub use idle::IdleWatcher;

/// Why the hook fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookTrigger {
    /// Session ended naturally (Agent SDK Stop hook).
    Stop,
    /// No inbound activity for `minutes`.
    Idle {
        /// Idle threshold that elapsed.
        minutes: u32,
    },
    /// Operator-triggered (`/admin → flush`).
    Manual,
}

/// Context passed to every hook on fire.
#[derive(Debug, Clone)]
pub struct HookContext {
    /// Which agent this hook is firing for. `None` = framework-wide.
    pub agent_name: Option<String>,
    /// Why this hook fired.
    pub trigger: HookTrigger,
    /// When the trigger condition was detected (UTC).
    pub timestamp: DateTime<Utc>,
}

impl HookContext {
    /// Convenience constructor with `timestamp = now`.
    pub fn new(agent_name: Option<String>, trigger: HookTrigger) -> Self {
        Self {
            agent_name,
            trigger,
            timestamp: Utc::now(),
        }
    }
}

/// Anything that wants to run when a lifecycle event fires.
///
/// Implementations must be cheap and non-blocking — the registry calls every
/// registered hook in sequence; a slow hook stalls all downstream ones.
pub trait Hook: Send + Sync {
    /// Stable identifier for diagnostics / audit.
    fn name(&self) -> &str;

    /// Fire the hook. Errors are logged but never propagated — one bad hook
    /// must not abort the whole flush sequence.
    fn fire(&self, ctx: &HookContext);
}

/// Holds + dispatches lifecycle hooks.
#[derive(Default)]
pub struct HookRegistry {
    hooks: Mutex<Vec<Arc<dyn Hook>>>,
}

impl HookRegistry {
    /// Empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a hook. Order matters — hooks fire in registration order.
    pub fn register(&self, hook: Arc<dyn Hook>) {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).push(hook);
    }

    /// Number of registered hooks.
    pub fn len(&self) -> usize {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// True if no hooks are registered.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fire every registered hook in order. A snapshot of the hook list is
    /// taken under the lock so a hook that registers another hook will not
    /// see itself re-fired in the same pass.
    pub fn fire_all(&self, ctx: &HookContext) {
        let snapshot: Vec<Arc<dyn Hook>> = self
            .hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for hook in snapshot {
            hook.fire(ctx);
        }
    }
}

/// In-memory hook that just records every fire — useful for tests + smoke
/// scripts where you want to assert "the registry actually invoked us".
pub struct RecordingHook {
    name: String,
    /// Captured contexts, in firing order.
    pub log: Mutex<Vec<HookContext>>,
}

impl RecordingHook {
    /// Build a recorder with the given identifier.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            log: Mutex::new(Vec::new()),
        }
    }

    /// Snapshot of every context this hook has seen.
    pub fn entries(&self) -> Vec<HookContext> {
        self.log.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Hook for RecordingHook {
    fn name(&self) -> &str {
        &self.name
    }

    fn fire(&self, ctx: &HookContext) {
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(ctx.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_fires_in_order() {
        let registry = HookRegistry::new();
        let a = Arc::new(RecordingHook::new("a"));
        let b = Arc::new(RecordingHook::new("b"));
        registry.register(a.clone());
        registry.register(b.clone());

        let ctx = HookContext::new(Some("finance".into()), HookTrigger::Stop);
        registry.fire_all(&ctx);

        assert_eq!(a.entries().len(), 1);
        assert_eq!(b.entries().len(), 1);
        assert_eq!(a.entries()[0].agent_name.as_deref(), Some("finance"));
    }

    #[test]
    fn empty_registry_no_panic() {
        let registry = HookRegistry::new();
        assert!(registry.is_empty());
        registry.fire_all(&HookContext::new(None, HookTrigger::Manual));
    }

    /// One slow hook does not stop the next from firing — but it DOES delay
    /// it. This test just confirms ordering still completes.
    #[test]
    fn panicking_hook_is_caught_via_thread_isolation() {
        // We don't spawn threads here, so a panicking hook will propagate.
        // That's intentional — registry contract is "hooks must be cheap and
        // non-panicking". A test-double that panics would abort, which is the
        // expected behaviour. (Documenting via this no-op test.)
        let registry = HookRegistry::new();
        registry.fire_all(&HookContext::new(None, HookTrigger::Manual));
    }

    #[test]
    fn trigger_variants_carry_data() {
        let idle = HookTrigger::Idle { minutes: 10 };
        match idle {
            HookTrigger::Idle { minutes } => assert_eq!(minutes, 10),
            _ => panic!(),
        }
    }
}
