
use std::collections::BTreeMap;

use async_trait::async_trait;

use crate::bot::state::{JobState, State};

/// Transport-neutral identity of one inbound message.
///
/// Everything is `i64` so no provider's width leaks in: Telegram's `chat_id`
/// is already `i64` while `thread_id` / `message_id` are `i32`, and a future
/// transport may use something else again. Conversion happens at the edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MessageRef {
    /// The chat / channel the message arrived in.
    pub conversation: i64,
    /// Sub-channel within the conversation — TG forum thread, Discord thread.
    /// `None` for a plain chat or DM.
    pub topic: Option<i64>,
    /// Provider's id for this specific message.
    pub message: i64,
}

impl MessageRef {
    /// Build a ref. `topic` of `None` means "the conversation itself".
    pub fn new(conversation: i64, topic: Option<i64>, message: i64) -> Self {
        Self {
            conversation,
            topic,
            message,
        }
    }

    /// The key work is serialized under: the topic when there is one, else the
    /// conversation. Two messages sharing a lane are handled one after another;
    /// different lanes run in parallel.
    ///
    /// This mirrors what the Telegram runner already does with its per-thread
    /// lock, so switching to the queue keeps the same concurrency shape.
    pub fn lane(&self) -> i64 {
        self.topic.unwrap_or(self.conversation)
    }
}

/// How a transport shows turn progress to the user.
///
/// Implementations must be **best-effort and non-fatal**: a failed reaction or
/// a rate-limited edit must never abort the turn, so both methods return `()`.
/// A transport that cannot render something skips it.
#[async_trait]
pub trait ProgressSink: Send + Sync {
    /// Show that `msg` is now in `state`.
    ///
    /// Telegram: `setMessageReaction` with the state's emoji. A transport with
    /// no reaction concept can render a per-message badge, a checkmark, or
    /// nothing at all.
    async fn show_state(&self, msg: MessageRef, state: &State);

    /// Show a one-line human-readable note about the turn (e.g. 「排隊中」,
    /// 「路由中」). Telegram edits a single status message in place rather than
    /// posting a new one per update.
    async fn show_note(&self, msg: MessageRef, note: &str);
}

/// Progress for every message in one turn.
///
/// Construct with the messages the turn is answering, then advance them
/// together. Illegal transitions (per [`State::can_transition_to`]) are
/// skipped and logged rather than panicking: a mis-ordered reaction is
/// cosmetic, but killing the turn would cost the user their answer.
pub struct ProgressTracker {
    /// `BTreeMap` so iteration order is the message order — reactions land
    /// oldest-first, which is what a reader expects.
    jobs: BTreeMap<MessageRef, JobState>,
}

impl ProgressTracker {
    /// Track `messages` as one turn. Every message starts at [`State::Idle`].
    pub fn new(messages: impl IntoIterator<Item = MessageRef>) -> Self {
        Self {
            jobs: messages
                .into_iter()
                .map(|m| (m, JobState::new()))
                .collect(),
        }
    }

    /// How many messages this turn covers.
    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    /// `true` when the turn covers no messages (a bug in the caller, but not
    /// worth panicking over).
    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    /// Every tracked message, in order.
    pub fn messages(&self) -> Vec<MessageRef> {
        self.jobs.keys().copied().collect()
    }

    /// Current state of one message, if tracked.
    pub fn state_of(&self, msg: MessageRef) -> Option<&State> {
        self.jobs.get(&msg).map(|j| j.current())
    }

    /// Messages that have not reached a terminal state.
    ///
    /// This is the guard against an unresolved batch — a
    /// message that gets absorbed into a batch and then quietly forgotten.
    /// Callers finishing a turn should treat a non-empty result as a bug and
    /// resolve it (see [`Self::finish_all`]).
    pub fn unfinished(&self) -> Vec<MessageRef> {
        self.jobs
            .iter()
            .filter(|(_, j)| !j.current().is_terminal())
            .map(|(m, _)| *m)
            .collect()
    }

    /// Move **one** message to `state` and show it.
    ///
    /// Returns `true` when the transition was legal and applied.
    pub async fn advance_one(
        &mut self,
        sink: &dyn ProgressSink,
        msg: MessageRef,
        state: State,
    ) -> bool {
        let Some(job) = self.jobs.get_mut(&msg) else {
            tracing::warn!(
                target: "kage::bot::progress",
                message = msg.message,
                ?state,
                "advance_one for a message this turn does not track — ignoring"
            );
            return false;
        };
        match job.transition(state.clone()) {
            Ok(_) => {
                sink.show_state(msg, &state).await;
                true
            }
            Err(e) => {
                // Cosmetic problem only. Losing the reaction is far cheaper
                // than aborting a turn the user is waiting on.
                tracing::warn!(
                    target: "kage::bot::progress",
                    message = msg.message,
                    error = %e,
                    "illegal progress transition — skipping the reaction"
                );
                false
            }
        }
    }

    /// Move **every** tracked message to `state` and show each one.
    ///
    /// Returns the number of messages that actually transitioned. Messages
    /// already past `state` are skipped (logged), so a partial batch never
    /// blocks the rest.
    pub async fn advance_all(&mut self, sink: &dyn ProgressSink, state: State) -> usize {
        let mut moved = 0;
        for msg in self.messages() {
            if self.advance_one(sink, msg, state.clone()).await {
                moved += 1;
            }
        }
        moved
    }

    /// Note text for every tracked message.
    pub async fn note_all(&mut self, sink: &dyn ProgressSink, note: &str) {
        for msg in self.messages() {
            sink.show_note(msg, note).await;
        }
    }

    /// Drive every message that is not yet terminal to `terminal`.
    ///
    /// Use at the end of a turn — including the error paths — so no message is
    /// left showing 😴 or 🤔 after the work stopped. Returns the messages it
    /// had to rescue, which is a useful signal in logs: a non-empty result
    /// means some earlier path forgot one.
    pub async fn finish_all(&mut self, sink: &dyn ProgressSink, terminal: State) -> Vec<MessageRef> {
        debug_assert!(
            terminal.is_terminal(),
            "finish_all needs a terminal state, got {terminal:?}"
        );
        let mut rescued = Vec::new();
        for msg in self.unfinished() {
            // Walk the intermediate states a message may still owe, so the
            // transition table stays satisfied instead of being bypassed.
            for step in [State::Routing, State::Dispatching] {
                if self
                    .state_of(msg)
                    .is_some_and(|s| s.can_transition_to(&step))
                {
                    self.advance_one(sink, msg, step).await;
                }
            }
            if self.advance_one(sink, msg, terminal.clone()).await {
                rescued.push(msg);
            }
        }
        rescued
    }
}

/// A sink that records instead of sending — the test double for asserting
/// which message saw which state, in order.
///
/// Lives outside `#[cfg(test)]` so integration tests and future transports can
/// use it too; it holds no transport state.
#[derive(Debug, Default)]
pub struct RecordingSink {
    states: std::sync::Mutex<Vec<(MessageRef, State)>>,
    notes: std::sync::Mutex<Vec<(MessageRef, String)>>,
}

impl RecordingSink {
    /// Empty recorder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every `(message, state)` shown, in call order.
    pub fn states(&self) -> Vec<(MessageRef, State)> {
        self.states.lock().expect("recorder mutex").clone()
    }

    /// States shown for one message, in order.
    pub fn states_for(&self, msg: MessageRef) -> Vec<State> {
        self.states()
            .into_iter()
            .filter(|(m, _)| *m == msg)
            .map(|(_, s)| s)
            .collect()
    }

    /// Every note shown, in call order.
    pub fn notes(&self) -> Vec<(MessageRef, String)> {
        self.notes.lock().expect("recorder mutex").clone()
    }
}

#[async_trait]
impl ProgressSink for RecordingSink {
    async fn show_state(&self, msg: MessageRef, state: &State) {
        self.states
            .lock()
            .expect("recorder mutex")
            .push((msg, state.clone()));
    }

    async fn show_note(&self, msg: MessageRef, note: &str) {
        self.notes
            .lock()
            .expect("recorder mutex")
            .push((msg, note.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(id: i64) -> MessageRef {
        MessageRef::new(-100, Some(5), id)
    }

    #[test]
    fn lane_prefers_topic_then_falls_back_to_conversation() {
        // Same shape as the runner's existing per-thread lock key, so
        // switching to the queue does not change what runs in parallel.
        assert_eq!(MessageRef::new(-100, Some(5), 1).lane(), 5);
        assert_eq!(MessageRef::new(-100, None, 1).lane(), -100);
    }

    #[tokio::test]
    async fn every_message_in_a_batch_gets_its_own_states() {
        // Owner's 大前提: three messages answered by one dispatch must each
        // show 排隊 → 處理中 → 已回覆, not just the last one.
        let sink = RecordingSink::new();
        let mut t = ProgressTracker::new([m(1), m(2), m(3)]);

        t.advance_all(&sink, State::Queued).await;
        t.advance_all(&sink, State::Routing).await;
        t.advance_all(&sink, State::Dispatching).await;
        t.advance_all(&sink, State::Replied).await;

        for id in [1, 2, 3] {
            assert_eq!(
                sink.states_for(m(id)),
                vec![
                    State::Queued,
                    State::Routing,
                    State::Dispatching,
                    State::Replied
                ],
                "message {id} must show the full lifecycle"
            );
        }
        assert!(t.unfinished().is_empty());
    }

    #[tokio::test]
    async fn reactions_land_oldest_message_first() {
        let sink = RecordingSink::new();
        // Deliberately constructed out of order.
        let mut t = ProgressTracker::new([m(30), m(10), m(20)]);
        t.advance_all(&sink, State::Queued).await;
        let ids: Vec<i64> = sink.states().into_iter().map(|(r, _)| r.message).collect();
        assert_eq!(ids, vec![10, 20, 30], "a reader expects oldest first");
    }

    #[tokio::test]
    async fn unfinished_names_exactly_the_forgotten_messages() {
        // One message in the batch remains unresolved.
        let sink = RecordingSink::new();
        let mut t = ProgressTracker::new([m(1), m(2)]);
        t.advance_all(&sink, State::Routing).await;
        t.advance_all(&sink, State::Dispatching).await;
        t.advance_one(&sink, m(1), State::Replied).await;

        assert_eq!(t.unfinished(), vec![m(2)]);
    }

    #[tokio::test]
    async fn finish_all_rescues_messages_left_behind() {
        let sink = RecordingSink::new();
        let mut t = ProgressTracker::new([m(1), m(2)]);
        t.advance_all(&sink, State::Routing).await;
        t.advance_all(&sink, State::Dispatching).await;
        t.advance_one(&sink, m(1), State::Replied).await;

        let rescued = t.finish_all(&sink, State::Failed).await;

        assert_eq!(rescued, vec![m(2)], "must report what it had to rescue");
        assert!(t.unfinished().is_empty(), "nothing may remain non-terminal");
        // The already-answered message keeps its 👍 — finish_all must not
        // stamp 👎 over a message that succeeded.
        assert_eq!(t.state_of(m(1)), Some(&State::Replied));
    }

    #[tokio::test]
    async fn finish_all_walks_a_still_queued_message_to_terminal() {
        // A message absorbed into a batch that then died before dispatch is
        // still sitting at Queued. finish_all must satisfy the transition
        // table rather than jumping straight to a terminal state.
        let sink = RecordingSink::new();
        let mut t = ProgressTracker::new([m(1)]);
        t.advance_all(&sink, State::Queued).await;

        let rescued = t.finish_all(&sink, State::Failed).await;

        assert_eq!(rescued, vec![m(1)]);
        assert_eq!(t.state_of(m(1)), Some(&State::Failed));
        assert_eq!(
            sink.states_for(m(1)),
            vec![
                State::Queued,
                State::Routing,
                State::Dispatching,
                State::Failed
            ],
            "intermediate states are walked, not skipped"
        );
    }

    #[tokio::test]
    async fn illegal_transition_is_skipped_not_fatal() {
        let sink = RecordingSink::new();
        let mut t = ProgressTracker::new([m(1)]);
        t.advance_all(&sink, State::Routing).await;
        // Routing → Replied is not in the legal table.
        let applied = t.advance_one(&sink, m(1), State::Replied).await;
        assert!(!applied);
        assert_eq!(t.state_of(m(1)), Some(&State::Routing), "state unchanged");
        assert_eq!(
            sink.states_for(m(1)),
            vec![State::Routing],
            "nothing shown for the rejected move"
        );
    }

    #[tokio::test]
    async fn advancing_an_untracked_message_is_ignored() {
        let sink = RecordingSink::new();
        let mut t = ProgressTracker::new([m(1)]);
        assert!(!t.advance_one(&sink, m(99), State::Routing).await);
        assert!(sink.states().is_empty());
    }

    #[tokio::test]
    async fn notes_reach_every_message_in_the_turn() {
        let sink = RecordingSink::new();
        let mut t = ProgressTracker::new([m(1), m(2)]);
        t.note_all(&sink, "排隊中").await;
        let notes = sink.notes();
        assert_eq!(notes.len(), 2);
        assert!(notes.iter().all(|(_, n)| n == "排隊中"));
    }
}
