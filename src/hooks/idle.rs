
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use tokio::time::sleep;

/// Default idle threshold (10 minutes).
pub const DEFAULT_IDLE: Duration = Duration::from_secs(60 * 10);

/// Tracks last-activity timestamp and reports when the threshold elapses.
#[derive(Clone)]
pub struct IdleWatcher {
    threshold: Duration,
    last_activity: Arc<Mutex<Instant>>,
}

impl IdleWatcher {
    /// Build a watcher with `threshold`.
    pub fn new(threshold: Duration) -> Self {
        Self {
            threshold,
            last_activity: Arc::new(Mutex::new(Instant::now())),
        }
    }

    /// Build a watcher with the default 10-minute threshold.
    pub fn default_threshold() -> Self {
        Self::new(DEFAULT_IDLE)
    }

    /// Register an inbound activity (resets the idle clock).
    pub async fn touch(&self) {
        *self.last_activity.lock().await = Instant::now();
    }

    /// Sleep until the configured `threshold` has elapsed since the most
    /// recent [`touch`]. Returns the actual elapsed duration.
    ///
    /// On wake-up it re-checks the activity timestamp; if a `touch` happened
    /// during the sleep, it sleeps again for the remaining duration. So the
    /// caller can fire hooks immediately on return without re-checking.
    pub async fn wait_for_idle(&self) -> Duration {
        loop {
            let last = *self.last_activity.lock().await;
            let elapsed = last.elapsed();
            if elapsed >= self.threshold {
                return elapsed;
            }
            sleep(self.threshold - elapsed).await;
        }
    }

    /// Snapshot of how long it has been since the last touch.
    pub async fn since_last_activity(&self) -> Duration {
        self.last_activity.lock().await.elapsed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn touch_resets_clock() {
        let w = IdleWatcher::new(Duration::from_secs(60));
        sleep(Duration::from_millis(20)).await;
        let before = w.since_last_activity().await;
        assert!(before >= Duration::from_millis(20));
        w.touch().await;
        let after = w.since_last_activity().await;
        assert!(after < before);
    }

    #[tokio::test]
    async fn wait_for_idle_fires_after_threshold() {
        let w = IdleWatcher::new(Duration::from_millis(50));
        let start = Instant::now();
        let elapsed = w.wait_for_idle().await;
        let actual = start.elapsed();
        assert!(elapsed >= Duration::from_millis(50));
        assert!(actual >= Duration::from_millis(50));
    }

    #[tokio::test]
    async fn touch_during_wait_extends_deadline() {
        let w = IdleWatcher::new(Duration::from_millis(80));
        let cloned = w.clone();
        let touch_task = tokio::spawn(async move {
            sleep(Duration::from_millis(40)).await;
            cloned.touch().await;
        });

        let start = Instant::now();
        w.wait_for_idle().await;
        touch_task.await.unwrap();

        // Touch at +40ms reset the clock; wait should resolve no earlier than
        // 40 + 80 = 120ms from start.
        assert!(start.elapsed() >= Duration::from_millis(115));
    }

    #[test]
    fn default_threshold_is_10_minutes() {
        let w = IdleWatcher::default_threshold();
        assert_eq!(w.threshold, Duration::from_secs(600));
    }
}
