use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Per-chat Telegram API rate limiter.
///
/// Telegram limits `editMessageText` to ~30 edits/min per chat (all threads
/// share the same bucket). When two agents stream concurrently each fires at
/// 1 edit/2.5s = 24/min, but together they hit 48/min — over the cap.
///
/// Every `HttpTgSender` for the same chat holds a clone of this `Arc`. Before
/// each `editMessageText` call the sender calls `acquire()`, which blocks
/// until at least `min_interval` has elapsed since the last edit in this chat.
/// This serialises edits across concurrent agents without changing the
/// per-agent streaming cadence when there is no contention.
#[derive(Clone)]
pub struct TgChatRateLimiter {
    last_edit: Arc<Mutex<Option<Instant>>>,
    min_interval: Duration,
}

impl TgChatRateLimiter {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            last_edit: Arc::new(Mutex::new(None)),
            min_interval,
        }
    }

    /// Wait if necessary so that the gap between the previous edit and now
    /// is at least `min_interval`, then record the current time.
    pub async fn acquire(&self) {
        let mut guard = self.last_edit.lock().await;
        if let Some(prev) = *guard {
            let elapsed = prev.elapsed();
            if elapsed < self.min_interval {
                let wait = self.min_interval - elapsed;
                drop(guard);
                tokio::time::sleep(wait).await;
                guard = self.last_edit.lock().await;
            }
        }
        *guard = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn single_caller_acquires_immediately() {
        let limiter = TgChatRateLimiter::new(Duration::from_millis(50));
        let start = Instant::now();
        limiter.acquire().await;
        // First acquire should return almost immediately (no prior edit).
        assert!(start.elapsed() < Duration::from_millis(30));
    }

    #[tokio::test]
    async fn second_caller_waits_for_interval() {
        let limiter = TgChatRateLimiter::new(Duration::from_millis(100));
        limiter.acquire().await; // first call — sets last_edit
        let start = Instant::now();
        limiter.acquire().await; // second call — must wait ~100ms
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(80),
            "expected ≥80ms wait, got {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn concurrent_callers_are_serialised() {
        let limiter = TgChatRateLimiter::new(Duration::from_millis(50));
        let l1 = limiter.clone();
        let l2 = limiter.clone();

        let start = Instant::now();
        let h1 = tokio::spawn(async move { l1.acquire().await });
        let h2 = tokio::spawn(async move { l2.acquire().await });
        h1.await.unwrap();
        h2.await.unwrap();

        // Both should finish, total time ≥ one interval (50ms) since
        // one had to wait for the other.
        assert!(
            start.elapsed() >= Duration::from_millis(40),
            "expected concurrent callers to be serialised"
        );
    }

    #[tokio::test]
    async fn caller_after_interval_does_not_wait() {
        let limiter = TgChatRateLimiter::new(Duration::from_millis(50));
        limiter.acquire().await;
        tokio::time::sleep(Duration::from_millis(70)).await; // exceed interval
        let start = Instant::now();
        limiter.acquire().await;
        assert!(
            start.elapsed() < Duration::from_millis(30),
            "should not wait when interval already elapsed"
        );
    }
}
