//! Delivery retries and bounded reminders for a still-pending button card.
use std::time::{Duration, Instant};

/// A reminder does not resolve a request or extend its action deadline.
pub(crate) struct PromptRefresh {
    delivered: Option<u64>,
    retry_at: Instant,
    refresh_at: Instant,
}
impl PromptRefresh {
    pub(crate) fn new(now: Instant) -> Self {
        Self { delivered: None, retry_at: now, refresh_at: now }
    }
    pub(crate) fn due(&self, version: u64, waiting: bool, now: Instant) -> bool {
        now >= self.retry_at && (self.delivered != Some(version) || (waiting && now >= self.refresh_at))
    }
    pub(crate) fn sent(&mut self, version: u64, now: Instant) {
        self.delivered=Some(version);self.retry_at=now;self.refresh_at=now+Duration::from_secs(20);
    }
    pub(crate) fn failed(&mut self, now: Instant) { self.retry_at=now+Duration::from_secs(5); }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_delivery_retries_without_losing_the_notice() {
        let t=Instant::now();let mut p=PromptRefresh::new(t);
        assert!(p.due(0,false,t));p.failed(t);
        assert!(!p.due(0,false,t+Duration::from_secs(4)));
        assert!(p.due(0,false,t+Duration::from_secs(5)));
        p.sent(0,t+Duration::from_secs(5));
        assert!(!p.due(0,false,t+Duration::from_secs(30)));
        assert!(p.due(1,false,t+Duration::from_secs(6)));
    }
    #[test]
    fn only_pending_decisions_are_reminded_after_twenty_seconds() {
        let t=Instant::now();let mut p=PromptRefresh::new(t);p.sent(3,t);
        assert!(!p.due(3,true,t+Duration::from_secs(19)));
        assert!(p.due(3,true,t+Duration::from_secs(20)));
        assert!(!p.due(3,false,t+Duration::from_secs(20)));
        p.sent(3,t+Duration::from_secs(20));
        assert!(!p.due(3,true,t+Duration::from_secs(21)));
    }
}
