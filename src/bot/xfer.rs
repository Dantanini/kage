
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use tokio::sync::Mutex;

/// One pending cross-thread transfer awaiting a button click.
#[derive(Clone, Debug)]
pub struct XferEntry {
    /// Agent name the question should be re-dispatched to.
    pub target_agent: String,
    /// Original user text — exactly what was typed in the source
    /// thread before the originating agent emitted its redirect
    /// reply.
    pub original_text: String,
    /// The role of the user who originally asked (`"owner"` /
    /// `"partner"` / etc.). Used as `source_role` on the re-dispatch
    /// so boundary checks still apply.
    pub source_role: String,
    /// When this entry was stashed. Used for TTL purging.
    pub ts: DateTime<Utc>,
}

/// In-memory pool of pending transfers awaiting a `→ 轉到 X` click.
///
/// Cheap to clone (Arc-shared inner map). Plumbed through
/// `BotServices`.
#[derive(Clone)]
pub struct XferPool {
    inner: Arc<Mutex<HashMap<String, XferEntry>>>,
    counter: Arc<AtomicU64>,
    ttl: Duration,
}

impl Default for XferPool {
    fn default() -> Self {
        Self::new()
    }
}

impl XferPool {
    /// Empty pool with the default 1-hour TTL.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            counter: Arc::new(AtomicU64::new(0)),
            ttl: Duration::hours(1),
        }
    }

    /// Stash `entry` and return the short id the inline button will
    /// carry. Purges expired entries on every insert so the pool
    /// stays bounded.
    pub async fn insert(&self, entry: XferEntry) -> String {
        let id = self.next_id();
        let mut guard = self.inner.lock().await;
        // Purge expired entries first.
        let cutoff = Utc::now() - self.ttl;
        guard.retain(|_, v| v.ts >= cutoff);
        guard.insert(id.clone(), entry);
        id
    }

    /// Inspect a transfer without consuming it. The caller acquires the target
    /// session before calling `take`, so a busy target leaves the button usable.
    pub async fn peek(&self, id: &str) -> Option<XferEntry> {
        self.inner.lock().await.get(id).cloned()
    }

    /// Pull (and remove) the entry for `id`. Returns `None` if it
    /// expired, was already consumed, or never existed.
    pub async fn take(&self, id: &str) -> Option<XferEntry> {
        self.inner.lock().await.remove(id)
    }

    fn next_id(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        // 9-digit decimal stays under callback_data's 64-byte cap
        // even with the `xfer:` prefix.
        format!("{n:09}")
    }
}

/// Parsed `xfer:` callback. Wire format: `xfer:<id>` (9 digits).
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct XferCallback {
    pub id: String,
}

impl XferCallback {
    /// Encode for `InlineKeyboardButton::callback_data`.
    pub fn to_data(&self) -> String {
        format!("xfer:{}", self.id)
    }

    /// Parse `callback_data`. Returns `None` for non-xfer payloads —
    /// callers fall through to other dispatchers.
    pub fn from_data(data: &str) -> Option<Self> {
        let id = data.strip_prefix("xfer:")?;
        if id.is_empty() {
            return None;
        }
        Some(Self { id: id.to_string() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(target: &str, text: &str) -> XferEntry {
        XferEntry {
            target_agent: target.into(),
            original_text: text.into(),
            source_role: "owner".into(),
            ts: Utc::now(),
        }
    }

    #[tokio::test]
    async fn insert_then_take_round_trips() {
        let pool = XferPool::new();
        let id = pool.insert(entry("財務", "投資問題")).await;
        let got = pool.take(&id).await.unwrap();
        assert_eq!(got.target_agent, "財務");
        assert_eq!(got.original_text, "投資問題");
    }

    #[tokio::test]
    async fn inspecting_a_busy_transfer_preserves_the_entry_and_original_timestamp() {
        let pool=XferPool::new();let original=entry("target","question");let ts=original.ts;
        let id=pool.insert(original).await;
        for _ in 0..2 {
            let pending=pool.peek(&id).await.unwrap();
            assert_eq!(pending.original_text,"question");assert_eq!(pending.ts,ts);
        }
        assert!(pool.take(&id).await.is_some());
        assert!(pool.peek(&id).await.is_none());
        assert!(pool.take(&id).await.is_none());
    }

    #[tokio::test]
    async fn take_unknown_id_returns_none() {
        let pool = XferPool::new();
        assert!(pool.take("000000999").await.is_none());
    }

    #[tokio::test]
    async fn double_take_second_returns_none() {
        let pool = XferPool::new();
        let id = pool.insert(entry("財務", "x")).await;
        assert!(pool.take(&id).await.is_some());
        assert!(pool.take(&id).await.is_none());
    }

    #[tokio::test]
    async fn ids_are_unique_per_pool() {
        let pool = XferPool::new();
        let a = pool.insert(entry("a", "x")).await;
        let b = pool.insert(entry("b", "y")).await;
        let c = pool.insert(entry("c", "z")).await;
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert_ne!(a, c);
    }

    #[test]
    fn callback_round_trips() {
        let cb = XferCallback { id: "000000042".into() };
        let data = cb.to_data();
        assert!(data.len() < 64);
        assert_eq!(XferCallback::from_data(&data), Some(cb));
    }

    #[test]
    fn callback_rejects_other_prefixes() {
        assert!(XferCallback::from_data("appr:1:ao").is_none());
        assert!(XferCallback::from_data("xfer:").is_none());
        assert!(XferCallback::from_data("").is_none());
    }
}
