
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

/// One turn currently being worked on.
#[derive(Debug, Clone)]
pub struct InFlightTurn {
    /// Agent doing the work.
    pub agent: String,
    /// Role that asked (`owner` / `partner` / `cron`).
    pub source_role: String,
    /// When the dispatch started.
    pub started: Instant,
}

impl InFlightTurn {
    /// How long this turn has been running.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

/// The list. Cheap to clone (`Arc` inside), shared via `BotServices`.
#[derive(Clone, Default)]
pub struct InFlightRegistry {
    inner: Arc<Mutex<HashMap<u64, InFlightTurn>>>,
}

impl InFlightRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that `agent` started a turn for `source_role`. The returned
    /// [`TurnTicket`] removes the entry when dropped, so an early return, a
    /// `?`, a panic or a timeout cannot leave a phantom "busy" agent behind —
    /// which would block `/deploy` forever with no way to clear it.
    pub async fn start(&self, agent: &str, source_role: &str) -> TurnTicket {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);

        self.inner.lock().await.insert(
            id,
            InFlightTurn {
                agent: agent.to_string(),
                source_role: source_role.to_string(),
                started: Instant::now(),
            },
        );
        TurnTicket {
            registry: self.inner.clone(),
            id,
        }
    }

    /// Everything currently in flight, longest-running first — the one most
    /// likely to be the expensive job you are about to kill.
    pub async fn snapshot(&self) -> Vec<InFlightTurn> {
        let mut v: Vec<InFlightTurn> = self.inner.lock().await.values().cloned().collect();
        v.sort_by_key(|t| std::cmp::Reverse(t.elapsed()));
        v
    }

    /// Whether anything is running at all.
    pub async fn is_busy(&self) -> bool {
        !self.inner.lock().await.is_empty()
    }

    /// Whether `agent` specifically has a turn in flight. The cross-agent
    /// live relay (KAGE_ASK Phase 3) checks this before waking the target:
    /// a mid-turn agent is never barged in on — the relay degrades to the
    /// Phase-1 summary read instead.
    pub async fn agent_busy(&self, agent: &str) -> bool {
        self.inner.lock().await.values().any(|t| t.agent == agent)
    }
}

/// Removes its registry entry on drop. Hold it for the duration of the turn.
pub struct TurnTicket {
    registry: Arc<Mutex<HashMap<u64, InFlightTurn>>>,
    id: u64,
}

impl Drop for TurnTicket {
    fn drop(&mut self) {
        // Drop is sync; the map is behind an async mutex. `try_lock` succeeds
        // in the normal case (nothing else holds it at turn end). If it is
        // contended, hand the removal to a task rather than blocking the
        // runtime — a stale entry for a few milliseconds is harmless, a
        // blocked reactor is not.
        if let Ok(mut g) = self.registry.try_lock() {
            g.remove(&self.id);
            return;
        }
        let registry = self.registry.clone();
        let id = self.id;
        tokio::spawn(async move {
            registry.lock().await.remove(&id);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_started_turn_shows_up_and_a_finished_one_does_not() {
        let reg = InFlightRegistry::new();
        assert!(!reg.is_busy().await, "empty registry must not report busy");

        {
            let _ticket = reg.start("故事編輯室", "owner").await;
            let snap = reg.snapshot().await;
            assert_eq!(snap.len(), 1);
            assert_eq!(snap[0].agent, "故事編輯室");
            assert_eq!(snap[0].source_role, "owner");
            assert!(reg.is_busy().await);
        }
        // Ticket dropped → entry gone. Give a spawned fallback a chance.
        tokio::task::yield_now().await;
        assert!(
            !reg.is_busy().await,
            "a finished turn must not keep reporting busy — a phantom entry \
             would block /deploy with no way to clear it"
        );
    }

    #[tokio::test]
    async fn agent_busy_reports_only_the_named_agent() {
        // The cross-agent live relay (KAGE_ASK Phase 3) must not wake an
        // agent that is mid-turn — but a DIFFERENT agent being busy is no
        // reason to hold back. Global `is_busy` can't tell these apart.
        let reg = InFlightRegistry::new();
        assert!(!reg.agent_busy("旅遊").await, "idle registry: nobody busy");

        {
            let _ticket = reg.start("旅遊", "owner").await;
            assert!(reg.agent_busy("旅遊").await, "旅遊 is mid-turn");
            assert!(
                !reg.agent_busy("財務").await,
                "財務 has no turn — a false positive here would push every \
                 relay onto the summary fallback while anything at all runs"
            );
        }
        tokio::task::yield_now().await;
        assert!(
            !reg.agent_busy("旅遊").await,
            "finished turn must clear — a phantom busy would permanently \
             degrade the live relay to summary fallback"
        );
    }

    #[tokio::test]
    async fn two_people_can_have_the_same_agent_mid_turn() {
        let reg = InFlightRegistry::new();
        let _a = reg.start("小綠隊", "owner").await;
        let _b = reg.start("小綠隊", "partner").await;

        let snap = reg.snapshot().await;
        assert_eq!(snap.len(), 2, "both turns must be tracked: {snap:?}");
        let roles: Vec<&str> = snap.iter().map(|t| t.source_role.as_str()).collect();
        assert!(roles.contains(&"owner") && roles.contains(&"partner"));
    }

    #[tokio::test]
    async fn snapshot_puts_the_longest_running_turn_first() {
        let reg = InFlightRegistry::new();
        let _old = reg.start("故事編輯室", "owner").await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _new = reg.start("財務", "owner").await;

        let snap = reg.snapshot().await;
        assert_eq!(
            snap[0].agent, "故事編輯室",
            "longest-running first — that is the one most expensive to kill"
        );
    }

    #[test]
    fn the_dispatch_path_actually_registers_its_turn() {
        let src = include_str!("pipeline.rs");
        let tests_start = src.find("#[cfg(test)]").unwrap_or(src.len());
        let body = &src[..tests_start];

        assert_eq!(
            body.matches("reg.start(&target.handle.name, &role_name)").count(),
            1,
            "the dispatch path must register the turn exactly once — 0 means \
             `/deploy` reports every agent idle while they work; >1 means a \
             dead arm was left behind and the live one may not be the one \
             that runs"
        );
        assert!(
            body.contains("let _turn_ticket"),
            "the ticket must be bound for the duration of the dispatch; \
             dropping it immediately would clear the entry at once"
        );
        // A dead first arm silently shadows the real one — mutation ③a.
        assert!(
            !body.contains("Some(_reg) => None"),
            "an arm that ignores the registry shadows the registering arm"
        );
    }

    #[test]
    fn the_tg_entry_point_passes_the_registry_to_the_pipeline() {
        let src = include_str!("teloxide_runner.rs");
        let tests_start = src.find("#[cfg(test)]").unwrap_or(src.len());
        assert!(
            src[..tests_start].contains("Some(&services.in_flight)"),
            "handle_inbound is being called without the in-flight registry — \
             the whole mechanism is inert"
        );
    }

    #[tokio::test]
    async fn dropping_a_ticket_early_still_clears_it() {
        // A turn that errors out returns early; the entry must not survive.
        let reg = InFlightRegistry::new();
        {
            let ticket = reg.start("財務", "owner").await;
            drop(ticket);
        }
        tokio::task::yield_now().await;
        assert!(!reg.is_busy().await);
    }
}
