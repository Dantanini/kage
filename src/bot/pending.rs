//! R32 — multi-turn admin conversation state.
//!
//! Some admin commands need a follow-up message from the operator —
//! `/rename` for example asks "what's the new name?" after the agent
//! is picked. Plain TG groups have no built-in way to scope the
//! follow-up to a single user, so a chatty supergroup ends up with
//! anyone's next message being eaten as the new name.
//!
//! [`PendingPrompts`] solves it with three guards stacked together:
//!
//! 1. **user_id match** — only the owner who issued the original
//!    command can resolve their pending prompt.
//! 2. **reply_to_message_id match** — the operator must hit "reply"
//!    on the bot's question, not just type in chat. So even owner's
//!    casual typing isn't mistaken for input.
//! 3. **TTL (default 5 min)** — a stale prompt expires and falls back
//!    to normal pipeline. Operator can issue `/rename` again.
//!
//! Entries are removed when consumed via [`take_if_match`] so a
//! single click never resolves twice. Concurrent prompts from the
//! same user replace earlier ones (rare; e.g. `/rename` then
//! `/effort` mid-prompt).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

/// Default lifetime for a pending prompt.
pub const DEFAULT_TTL: Duration = Duration::from_secs(300);

/// What the operator was asked to provide. New variants land here as
/// new multi-turn admin commands ship.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptKind {
    /// `/rename` is waiting for a new name for the named agent +
    /// forum thread combo. The handler renames the topic, mv's the
    /// agent dir, and updates config.yaml.
    RenameAgent {
        /// Existing agent name (matches config.yaml).
        agent_name: String,
        /// Forum thread the agent owns.
        thread_id: i32,
    },
}

/// One pending prompt awaiting the operator's reply.
#[derive(Debug, Clone)]
pub struct PendingPrompt {
    /// Owner's TG user id — only this user can resolve the prompt.
    pub user_id: i64,
    /// Chat the prompt was posted in.
    pub chat_id: i64,
    /// Message id of the bot's question. Resolving message must set
    /// `reply_to_message_id` to this.
    pub prompt_message_id: i32,
    /// What the operator is being asked.
    pub kind: PromptKind,
    /// When the prompt was registered (for TTL).
    pub created_at: Instant,
}

impl PendingPrompt {
    /// True when the prompt has outlived `ttl`.
    pub fn is_expired(&self, ttl: Duration) -> bool {
        self.created_at.elapsed() > ttl
    }
}

/// Shared in-memory pending-prompt map keyed by user_id (one pending
/// prompt per user at a time; later prompts overwrite earlier).
#[derive(Clone, Debug)]
pub struct PendingPrompts {
    inner: Arc<Mutex<HashMap<i64, PendingPrompt>>>,
    ttl: Duration,
}

impl Default for PendingPrompts {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            ttl: DEFAULT_TTL,
        }
    }
}

impl PendingPrompts {
    /// Build an empty pending-prompts store with the default TTL.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build with a custom TTL (tests use shorter for fast assertions).
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            ttl,
        }
    }

    /// Register a prompt. Replaces any earlier pending prompt for the
    /// same user (the operator gave up on the previous one).
    pub async fn set(&self, prompt: PendingPrompt) {
        let mut guard = self.inner.lock().await;
        guard.insert(prompt.user_id, prompt);
    }

    /// Consume the matching prompt if the incoming message satisfies
    /// all three guards (user_id, reply_to_message_id, TTL). Returns
    /// `None` when no match — caller continues with normal pipeline.
    ///
    /// Consuming removes the entry so a duplicate reply doesn't
    /// double-trigger the action.
    pub async fn take_if_match(
        &self,
        user_id: i64,
        reply_to_message_id: i32,
    ) -> Option<PendingPrompt> {
        let mut guard = self.inner.lock().await;
        let entry = guard.get(&user_id)?;
        if entry.prompt_message_id != reply_to_message_id {
            return None;
        }
        if entry.is_expired(self.ttl) {
            // Drop the expired entry so it can't haunt us later.
            guard.remove(&user_id);
            return None;
        }
        guard.remove(&user_id)
    }

    /// Drop expired entries. Cheap O(n) scan; n is small (≤ owners).
    /// Returns how many were dropped.
    pub async fn gc_expired(&self) -> usize {
        let mut guard = self.inner.lock().await;
        let before = guard.len();
        guard.retain(|_, p| !p.is_expired(self.ttl));
        before - guard.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn prompt(user_id: i64, msg_id: i32, agent: &str) -> PendingPrompt {
        PendingPrompt {
            user_id,
            chat_id: -10_001,
            prompt_message_id: msg_id,
            kind: PromptKind::RenameAgent {
                agent_name: agent.to_string(),
                thread_id: 66,
            },
            created_at: Instant::now(),
        }
    }

    #[tokio::test]
    async fn take_returns_none_when_no_prompt() {
        let p = PendingPrompts::new();
        assert!(p.take_if_match(100000001, 100).await.is_none());
    }

    #[tokio::test]
    async fn take_matches_user_and_reply() {
        let p = PendingPrompts::new();
        p.set(prompt(100000001, 100, "travel")).await;
        let got = p.take_if_match(100000001, 100).await.unwrap();
        assert!(matches!(
            got.kind,
            PromptKind::RenameAgent { agent_name, .. } if agent_name == "travel"
        ));
    }

    #[tokio::test]
    async fn take_rejects_wrong_user() {
        let p = PendingPrompts::new();
        p.set(prompt(100000001, 100, "travel")).await;
        // Partner replies to the same prompt — must not consume.
        assert!(p.take_if_match(100_000_002, 100).await.is_none());
        // Original user can still consume.
        assert!(p.take_if_match(100000001, 100).await.is_some());
    }

    #[tokio::test]
    async fn take_rejects_wrong_reply_target() {
        let p = PendingPrompts::new();
        p.set(prompt(100000001, 100, "travel")).await;
        // Owner replies to a DIFFERENT message — must not consume.
        assert!(p.take_if_match(100000001, 999).await.is_none());
        assert!(p.take_if_match(100000001, 100).await.is_some());
    }

    #[tokio::test]
    async fn take_consumes_only_once() {
        let p = PendingPrompts::new();
        p.set(prompt(100000001, 100, "travel")).await;
        assert!(p.take_if_match(100000001, 100).await.is_some());
        assert!(p.take_if_match(100000001, 100).await.is_none());
    }

    #[tokio::test]
    async fn ttl_expiry_drops_entry() {
        let p = PendingPrompts::with_ttl(Duration::from_millis(50));
        p.set(prompt(100000001, 100, "travel")).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(p.take_if_match(100000001, 100).await.is_none());
    }

    #[tokio::test]
    async fn gc_drops_expired_entries() {
        let p = PendingPrompts::with_ttl(Duration::from_millis(50));
        p.set(prompt(1, 1, "a")).await;
        p.set(prompt(2, 2, "b")).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        // Add a fresh one — gc should keep it.
        p.set(prompt(3, 3, "c")).await;
        let dropped = p.gc_expired().await;
        assert_eq!(dropped, 2);
        // Fresh entry survived.
        assert!(p.take_if_match(3, 3).await.is_some());
    }

    #[tokio::test]
    async fn newer_prompt_replaces_older_for_same_user() {
        let p = PendingPrompts::new();
        p.set(prompt(100000001, 100, "travel")).await;
        p.set(prompt(100000001, 200, "財務")).await;
        // Old prompt's message id no longer matches.
        assert!(p.take_if_match(100000001, 100).await.is_none());
        let got = p.take_if_match(100000001, 200).await.unwrap();
        assert!(matches!(
            got.kind,
            PromptKind::RenameAgent { agent_name, .. } if agent_name == "財務"
        ));
    }
}
