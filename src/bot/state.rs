//! R22 job state machine.
//!
//! Each inbound TG message owns a `JobState` that walks one of these
//! lifecycles:
//!
//! - Happy:   `Idle → Queued → Routing → Dispatching → Replied`
//! - Error:   `Idle → Queued → Routing → Dispatching → Failed`
//! - Blocked: `Idle → Queued → Routing → Dispatching → Blocked`
//!
//! For forum threads already bound to a specific agent (thread_id 映射
//! 直接命中 an agent in `config.yaml`), the `Queued` step may be skipped
//! when the queue is empty — we go `Idle → Routing → ...` directly.
//!
//! Each transition records a timestamp for audit purposes.
//!
//! Emojis are TG-Bot-API-7.0 reaction whitelist entries only. ✅ ❌ ⏳
//! ⌛ ⚙️ ⚒️ ✉️ are NOT on the whitelist and would 400 the
//! setMessageReaction call.

use std::time::Instant;

/// All possible states a job can be in.
///
/// `Idle` has no emoji (no reaction yet); the rest map 1:1 to a TG
/// whitelisted reaction emoji.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Idle,
    Queued,      // 😴
    Routing,     // 👀
    Dispatching, // 🤔
    Replied,     // 👍
    Failed,      // 👎
    Blocked,     // 🤷
}

impl State {
    /// TG-whitelisted emoji for the state, or `None` for stateless `Idle`.
    pub fn emoji(&self) -> Option<&'static str> {
        match self {
            State::Idle => None,
            State::Queued => Some("😴"),
            State::Routing => Some("👀"),
            State::Dispatching => Some("🤔"),
            State::Replied => Some("👍"),
            State::Failed => Some("👎"),
            State::Blocked => Some("🤷"),
        }
    }

    /// Whether transition `self → next` is allowed under the lifecycle rules
    /// in this module's doc comment.
    ///
    /// `Routing → Failed` is also allowed: routing-phase errors
    /// (BoundaryDenied, classifier crash, pipeline error before dispatch)
    /// terminate without ever reaching `Dispatching`. The 👎 reaction
    /// fires from that path. Reviewer-blocked is still
    /// `Dispatching → Blocked` only.
    pub fn can_transition_to(&self, next: &State) -> bool {
        use State::*;
        matches!(
            (self, next),
            (Idle, Queued)
                | (Idle, Routing)
                | (Queued, Routing)
                | (Routing, Dispatching)
                | (Routing, Failed)
                | (Dispatching, Replied)
                | (Dispatching, Failed)
                | (Dispatching, Blocked)
        )
    }

    /// Whether this state is terminal (no further transitions).
    pub fn is_terminal(&self) -> bool {
        matches!(self, State::Replied | State::Failed | State::Blocked)
    }
}

/// Tracks the lifecycle of a single inbound message. Pure data — no I/O.
/// The caller wires `transition` to a TG `setMessageReaction` call.
#[derive(Debug, Clone)]
pub struct JobState {
    current: State,
    history: Vec<(State, Instant)>,
    /// #86 scratchpad message id (TG MessageId.0). When set, status
    /// updates edit this message instead of sending new ones. `None`
    /// before the first scratchpad send or when scratchpad disabled.
    scratchpad_msg_id: Option<i32>,
}

impl JobState {
    /// New job at `Idle`.
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            current: State::Idle,
            history: vec![(State::Idle, now)],
            scratchpad_msg_id: None,
        }
    }

    /// #86: get the scratchpad message id (set after first send).
    pub fn scratchpad_msg_id(&self) -> Option<i32> {
        self.scratchpad_msg_id
    }

    /// #86: stash the scratchpad message id after first TG send.
    pub fn set_scratchpad_msg_id(&mut self, id: i32) {
        self.scratchpad_msg_id = Some(id);
    }

    pub fn current(&self) -> &State {
        &self.current
    }

    pub fn history(&self) -> &[(State, Instant)] {
        &self.history
    }

    /// Move to `next` if allowed. Returns `&self.current` on success, or
    /// `TransitionError` if the move violates the lifecycle.
    pub fn transition(&mut self, next: State) -> Result<&State, TransitionError> {
        if !self.current.can_transition_to(&next) {
            return Err(TransitionError {
                from: self.current.clone(),
                to: next,
            });
        }
        self.current = next.clone();
        self.history.push((next, Instant::now()));
        Ok(&self.current)
    }
}

impl Default for JobState {
    fn default() -> Self {
        Self::new()
    }
}

/// Illegal-transition error.
#[derive(Debug, Clone)]
pub struct TransitionError {
    pub from: State,
    pub to: State,
}

impl std::fmt::Display for TransitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "illegal state transition: {:?} → {:?}",
            self.from, self.to
        )
    }
}

impl std::error::Error for TransitionError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn idle_has_no_emoji() {
        assert_eq!(State::Idle.emoji(), None);
    }

    #[test]
    fn each_non_idle_state_has_emoji() {
        assert_eq!(State::Queued.emoji(), Some("😴"));
        assert_eq!(State::Routing.emoji(), Some("👀"));
        assert_eq!(State::Dispatching.emoji(), Some("🤔"));
        assert_eq!(State::Replied.emoji(), Some("👍"));
        assert_eq!(State::Failed.emoji(), Some("👎"));
        assert_eq!(State::Blocked.emoji(), Some("🤷"));
    }

    #[test]
    fn every_state_emoji_is_one_telegram_actually_accepts() {
        use crate::bot::teloxide_runner::TG_REACTION_EMOJI;
        for st in [
            State::Queued,
            State::Routing,
            State::Dispatching,
            State::Replied,
            State::Failed,
            State::Blocked,
        ] {
            let e = st.emoji().expect("非 Idle 狀態都要有表情");
            assert!(
                TG_REACTION_EMOJI.contains(&e),
                "{st:?} 用的 {e:?} 不在 Telegram 允許的清單裡，會回 400，使用者看不到任何反應"
            );
        }
    }

    #[test]
    fn emojis_all_distinct() {
        let states = [
            State::Queued,
            State::Routing,
            State::Dispatching,
            State::Replied,
            State::Failed,
            State::Blocked,
        ];
        let emojis: Vec<_> = states.iter().filter_map(|s| s.emoji()).collect();
        let unique: HashSet<_> = emojis.iter().collect();
        assert_eq!(emojis.len(), unique.len(), "duplicate emoji found");
    }

    #[test]
    fn happy_path_all_transitions_allowed() {
        let mut s = JobState::new();
        assert_eq!(s.current(), &State::Idle);

        s.transition(State::Queued).unwrap();
        s.transition(State::Routing).unwrap();
        s.transition(State::Dispatching).unwrap();
        s.transition(State::Replied).unwrap();

        assert_eq!(s.current(), &State::Replied);
        assert!(s.current().is_terminal());
        assert_eq!(s.history().len(), 5); // Idle + 4 transitions
    }

    #[test]
    fn forum_thread_can_skip_queue_idle_to_routing() {
        // forum thread already bound to agent: skip the queue stage
        let mut s = JobState::new();
        s.transition(State::Routing).unwrap();
        s.transition(State::Dispatching).unwrap();
        s.transition(State::Replied).unwrap();
        assert_eq!(s.current(), &State::Replied);
    }

    #[test]
    fn dispatch_to_failed_terminates() {
        let mut s = JobState::new();
        s.transition(State::Queued).unwrap();
        s.transition(State::Routing).unwrap();
        s.transition(State::Dispatching).unwrap();
        s.transition(State::Failed).unwrap();
        assert!(s.current().is_terminal());
    }

    #[test]
    fn dispatch_to_blocked_terminates() {
        let mut s = JobState::new();
        s.transition(State::Queued).unwrap();
        s.transition(State::Routing).unwrap();
        s.transition(State::Dispatching).unwrap();
        s.transition(State::Blocked).unwrap();
        assert!(s.current().is_terminal());
    }

    #[test]
    fn cannot_skip_dispatching_to_replied() {
        let mut s = JobState::new();
        s.transition(State::Queued).unwrap();
        s.transition(State::Routing).unwrap();
        let err = s.transition(State::Replied);
        assert!(err.is_err());
    }

    #[test]
    fn routing_to_failed_for_boundary_denied() {
        // BoundaryDenied / pipeline error before dispatch: terminates in
        // Routing → Failed.
        let mut s = JobState::new();
        s.transition(State::Routing).unwrap();
        s.transition(State::Failed).unwrap();
        assert!(s.current().is_terminal());
    }

    #[test]
    fn dispatching_to_routing_is_rejected() {
        let mut s = JobState::new();
        s.transition(State::Routing).unwrap();
        s.transition(State::Dispatching).unwrap();
        let err = s.transition(State::Routing);
        assert!(err.is_err());
    }

    #[test]
    fn cannot_transition_from_terminal_replied() {
        let mut s = JobState::new();
        s.transition(State::Queued).unwrap();
        s.transition(State::Routing).unwrap();
        s.transition(State::Dispatching).unwrap();
        s.transition(State::Replied).unwrap();
        let err = s.transition(State::Failed);
        assert!(err.is_err());
    }

    #[test]
    fn cannot_transition_from_terminal_failed() {
        let mut s = JobState::new();
        s.transition(State::Queued).unwrap();
        s.transition(State::Routing).unwrap();
        s.transition(State::Dispatching).unwrap();
        s.transition(State::Failed).unwrap();
        let err = s.transition(State::Replied);
        assert!(err.is_err());
    }

    #[test]
    fn cannot_backtrack_to_queued() {
        let mut s = JobState::new();
        s.transition(State::Queued).unwrap();
        s.transition(State::Routing).unwrap();
        let err = s.transition(State::Queued);
        assert!(err.is_err());
    }

    #[test]
    fn cannot_skip_queue_to_dispatching() {
        let mut s = JobState::new();
        let err = s.transition(State::Dispatching);
        assert!(err.is_err());
    }

    #[test]
    fn terminal_detection() {
        assert!(!State::Idle.is_terminal());
        assert!(!State::Queued.is_terminal());
        assert!(!State::Routing.is_terminal());
        assert!(!State::Dispatching.is_terminal());
        assert!(State::Replied.is_terminal());
        assert!(State::Failed.is_terminal());
        assert!(State::Blocked.is_terminal());
    }

    #[test]
    fn history_records_every_step() {
        let mut s = JobState::new();
        s.transition(State::Queued).unwrap();
        s.transition(State::Routing).unwrap();

        let hist = s.history();
        assert_eq!(hist.len(), 3);
        assert_eq!(hist[0].0, State::Idle);
        assert_eq!(hist[1].0, State::Queued);
        assert_eq!(hist[2].0, State::Routing);
        // each timestamp monotonically increases
        assert!(hist[0].1 <= hist[1].1);
        assert!(hist[1].1 <= hist[2].1);
    }

    #[test]
    fn transition_error_displays_states() {
        let err = TransitionError {
            from: State::Queued,
            to: State::Replied,
        };
        let msg = format!("{err}");
        assert!(msg.contains("Queued"));
        assert!(msg.contains("Replied"));
    }

    #[test]
    fn default_is_idle() {
        let s = JobState::default();
        assert_eq!(s.current(), &State::Idle);
        assert_eq!(s.history().len(), 1);
    }
}
