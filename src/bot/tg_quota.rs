
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

/// Telegram's per-chat floor: at most one message per second.
pub const MIN_GAP: Duration = Duration::from_millis(1000);

/// Telegram's per-group ceiling within [`WINDOW`].
///
/// 18, not 20. The two-message margin covers sends kage makes outside this
/// gate — reactions, `editMessageText`, `deleteMessage` — which Telegram counts
/// against the same allowance but which do not flow through `TgSender`.
/// Sitting exactly on a documented limit means the first thing you did not
/// account for puts you over it.
pub const PER_WINDOW: usize = 18;

/// The window [`PER_WINDOW`] is measured over.
pub const WINDOW: Duration = Duration::from_secs(60);

/// How long a single `acquire` will ever wait before giving up and letting the
/// caller try anyway.
///
/// A cap exists so a bug in the accounting can never wedge a turn forever; the
/// send that follows may well get a 429, and the retry + outbox path handles
/// that. Slow is recoverable, stuck is not.
pub const MAX_WAIT: Duration = Duration::from_secs(90);

/// Send history for one chat.
#[derive(Debug, Default)]
struct ChatWindow {
    /// Send instants inside the current window, oldest first.
    sends: VecDeque<Instant>,
}

impl ChatWindow {
    /// How long the caller must wait before a send would be within limits.
    /// `Duration::ZERO` means go now.
    fn wait_for(&mut self, now: Instant) -> Duration {
        while let Some(front) = self.sends.front() {
            if now.duration_since(*front) >= WINDOW {
                self.sends.pop_front();
            } else {
                break;
            }
        }

        // Per-second floor.
        let gap_wait = match self.sends.back() {
            Some(last) => {
                let since = now.duration_since(*last);
                MIN_GAP.checked_sub(since).unwrap_or(Duration::ZERO)
            }
            None => Duration::ZERO,
        };

        // Per-window ceiling: wait until the oldest send falls out.
        let window_wait = if self.sends.len() >= PER_WINDOW {
            match self.sends.front() {
                Some(oldest) => WINDOW
                    .checked_sub(now.duration_since(*oldest))
                    .unwrap_or(Duration::ZERO),
                None => Duration::ZERO,
            }
        } else {
            Duration::ZERO
        };

        gap_wait.max(window_wait)
    }

    fn record(&mut self, at: Instant) {
        self.sends.push_back(at);
    }
}

/// Per-chat send pacing, shared by every caller that talks to Telegram.
#[derive(Clone, Debug, Default)]
pub struct TgQuota {
    chats: Arc<Mutex<HashMap<i64, ChatWindow>>>,
}

impl TgQuota {
    pub fn new() -> Self {
        Self::default()
    }

    /// Block until sending to `chat_id` is within Telegram's limits, then
    /// record the send.
    ///
    /// Records **before** the network call rather than after. An optimistic
    /// count can only over-estimate how much has been sent, which errs toward
    /// waiting; counting on success would let a burst of failures leave the
    /// window looking empty while Telegram had already seen — and rejected —
    /// every one of them.
    pub async fn acquire(&self, chat_id: i64) {
        let mut waited = Duration::ZERO;
        loop {
            let wait = {
                let mut chats = self.chats.lock().await;
                let window = chats.entry(chat_id).or_default();
                let now = Instant::now();
                let wait = window.wait_for(now);
                if wait.is_zero() {
                    window.record(now);
                    return;
                }
                wait
            };

            if waited >= MAX_WAIT {
                tracing::warn!(
                    target: "kage::bot::tg_quota",
                    chat_id,
                    waited_secs = waited.as_secs(),
                    "quota wait exceeded the cap — sending anyway and letting \
                     the retry path deal with a 429 if there is one"
                );
                return;
            }

            let step = wait.min(Duration::from_secs(5));
            tracing::debug!(
                target: "kage::bot::tg_quota",
                chat_id,
                wait_ms = step.as_millis() as u64,
                "holding a send to stay under the Telegram limit"
            );
            tokio::time::sleep(step).await;
            waited += step;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window_with(n: usize, spacing: Duration, base: Instant) -> ChatWindow {
        let mut w = ChatWindow::default();
        for i in 0..n {
            w.record(base + spacing * (i as u32));
        }
        w
    }

    #[test]
    fn an_empty_window_sends_immediately() {
        let mut w = ChatWindow::default();
        assert_eq!(w.wait_for(Instant::now()), Duration::ZERO);
    }

    #[test]
    fn a_second_send_waits_out_the_one_per_second_floor() {
        let base = Instant::now();
        let mut w = window_with(1, Duration::ZERO, base);
        // 200 ms later → must still wait the remaining 800 ms.
        let wait = w.wait_for(base + Duration::from_millis(200));
        assert!(
            wait >= Duration::from_millis(700) && wait <= MIN_GAP,
            "expected the rest of the 1s gap, got {wait:?}"
        );
    }

    #[test]
    fn a_full_window_waits_for_the_oldest_send_to_age_out() {
        let base = Instant::now();
        // PER_WINDOW sends, 1s apart — the per-second floor is satisfied.
        let mut w = window_with(PER_WINDOW, MIN_GAP, base);
        let now = base + MIN_GAP * (PER_WINDOW as u32);
        let wait = w.wait_for(now);
        assert!(
            wait > Duration::ZERO,
            "a full window must hold the next send, got {wait:?}"
        );
        assert!(wait <= WINDOW, "never wait longer than the window itself");
    }

    #[test]
    fn sends_older_than_the_window_stop_counting() {
        let base = Instant::now();
        let mut w = window_with(PER_WINDOW, Duration::from_millis(10), base);
        // Everything has aged out.
        let wait = w.wait_for(base + WINDOW + Duration::from_secs(1));
        assert_eq!(wait, Duration::ZERO, "an aged-out window is a fresh window");
    }

    #[test]
    fn the_ceiling_stays_below_telegrams_documented_group_limit() {
        const TELEGRAM_GROUP_LIMIT: usize = 20;
        assert!(
            PER_WINDOW < TELEGRAM_GROUP_LIMIT,
            "{PER_WINDOW}/min leaves no room for reactions and edits, which \
             Telegram counts but which do not pass through this gate"
        );
        assert_eq!(WINDOW, Duration::from_secs(60), "the limit is per minute");
    }

    #[tokio::test]
    async fn acquire_is_immediate_when_nothing_has_been_sent() {
        let q = TgQuota::new();
        let started = Instant::now();
        q.acquire(-100).await;
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    #[tokio::test]
    async fn separate_chats_do_not_share_a_budget() {
        // Telegram's per-second floor is per chat. Two different chats must not
        // queue behind each other — kage DMs the owner while a group turn runs.
        let q = TgQuota::new();
        q.acquire(-100).await;
        let started = Instant::now();
        q.acquire(-200).await;
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "a different chat should not have waited"
        );
    }
}

/// Process-wide quota.
///
/// Telegram's limit belongs to the bot account, not to whoever happens to be
/// holding a [`crate::bot::tg_sender::TgSender`]. Senders are constructed
/// per-call all over kage, so a quota owned by the sender would hand every
/// caller its own private allowance — which is the same as having none.
pub fn global() -> &'static TgQuota {
    static Q: std::sync::OnceLock<TgQuota> = std::sync::OnceLock::new();
    Q.get_or_init(TgQuota::new)
}
