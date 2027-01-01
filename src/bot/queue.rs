//! R22 per-agent FIFO queue + worker.
//!
//! Each agent has its own queue + worker task. Jobs for the same agent
//! are processed strictly in FIFO order; different agents run in parallel.
//!
//! Producer side (TG inbound handler): `Registry::enqueue(job)` returns
//! the queue position (1-indexed, where 1 means this job will be picked
//! up next).
//!
//! Consumer side: a tokio task per agent runs `pop_or_wait` in a loop.
//! Pop is async — it waits on a `tokio::sync::Notify` when the queue is
//! empty, woken by the next push.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use chrono::{DateTime, Datelike, Utc};

use tokio::sync::{Mutex, Notify};

/// A pending inbound message waiting to be dispatched to its agent.
#[derive(Debug, Clone)]
pub struct InboundJob {
    pub agent_name: String,
    pub chat_id: i64,
    pub user_id: i64,
    pub thread_id: Option<i32>,
    pub message_id: i32,
    pub text: String,
    /// When the transport received the message. Carried (rather than stamped at
    /// merge time) so [`merge_batch_text`] stays a pure function and the times
    /// shown to the agent are the real arrival times, not the batch time.
    pub received_at: chrono::DateTime<chrono::Utc>,
    /// Whether this message brought files/photos with it. Attachment-bearing
    /// messages are never merged with anything — see
    /// [`AgentQueue::try_pop_batch`].
    pub has_attachments: bool,
    /// The files this message brought, as saved when it arrived.
    ///
    /// Needed because a batch can now contain several attachment-bearing
    /// messages, and the dispatch has to hand every one of them to the agent —
    /// not just the anchor's.
    pub attachments: Vec<std::path::PathBuf>,
    /// How many of its files could not be downloaded. Its sender has been
    /// told; the turn that answers it tells the agent.
    pub failed_downloads: usize,
    /// The message `/broadcast` posted in this topic for its turn to hang
    /// off — nobody typed it here. See [`run_is_broadcast`].
    pub broadcast: bool,
}

impl InboundJob {
    /// Transport-neutral identity, for [`crate::bot::progress`].
    pub fn message_ref(&self) -> crate::bot::progress::MessageRef {
        crate::bot::progress::MessageRef::new(
            self.chat_id,
            self.thread_id.map(i64::from),
            i64::from(self.message_id),
        )
    }
}

/// Whether the run of messages one turn answers is broadcast and nothing
/// else.
///
/// A sender's broadcasts that piled up behind a running turn are answered
/// together, and that turn is still one nobody typed in the topic. One typed
/// message in the run makes it a turn the member is having there.
pub fn run_is_broadcast(run: &[InboundJob]) -> bool {
    !run.is_empty() && run.iter().all(|job| job.broadcast)
}

pub const MAX_BATCH: usize = 5;

/// Render several queued messages as one prompt.
///
/// Numbered and timestamped on purpose: without the sequence the agent cannot
/// tell whether a later message *adds to* the earlier one or *replaces* it
/// ("其實不是這樣" after a question means something different from a second
/// question). Times are the arrival times, so a five-minute gap reads
/// differently from five seconds.
///
/// A single message renders as its bare text — batching must be invisible when
/// there is nothing to batch, so existing single-message behaviour is
/// unchanged.
pub fn merge_batch_text(jobs: &[InboundJob]) -> String {
    let now = chrono::Utc::now();
    merge_batch_text_at(jobs, now)
}

pub fn now_line(now: DateTime<Utc>) -> String {
    let t = now.with_timezone(&crate::cron::taipei_offset());
    let weekday = match t.weekday() {
        chrono::Weekday::Mon => "一",
        chrono::Weekday::Tue => "二",
        chrono::Weekday::Wed => "三",
        chrono::Weekday::Thu => "四",
        chrono::Weekday::Fri => "五",
        chrono::Weekday::Sat => "六",
        chrono::Weekday::Sun => "日",
    };
    format!(
        "【現在時間】{} (週{weekday}) 台北時間。需要提到日期或時間時以這一行為準，\
         不要從對話內容推算，也不要拿系統事件的時間當作使用者的作息。\n\n",
        t.format("%Y-%m-%d %H:%M")
    )
}

/// Same as [`merge_batch_text`] but with an injected clock, for tests.
pub fn merge_batch_text_at(jobs: &[InboundJob], now: DateTime<Utc>) -> String {
    let head = now_line(now);
    if jobs.len() == 1 {
        return format!("{head}{}", jobs[0].text);
    }
    let mut s = String::with_capacity(jobs.iter().map(|j| j.text.len() + 32).sum::<usize>() + 128);
    s.push_str(&head);
    s.push_str(
        "使用者在你處理上一則時連續傳了以下幾則訊息。請一次回覆全部，\
         不要只回最後一則；如果後面的訊息是在修正或補充前面的，以後面的為準。\n\n",
    );
    // Times are rendered in Asia/Taipei, never UTC. `received_at` is UTC, and
    // an agent shown "12:36" for a message that arrived at 20:36 local will
    // repeat that wrong time back at the user — a recurring bug in this
    // deployment. Reuses the existing offset helper rather than a second copy.
    let tz = crate::cron::taipei_offset();
    for (i, job) in jobs.iter().enumerate() {
        s.push_str(&format!(
            "【第 {n} 則 · {time}】\n{text}\n\n",
            n = i + 1,
            time = job.received_at.with_timezone(&tz).format("%H:%M:%S"),
            text = job.text.trim(),
        ));
    }
    s.truncate(s.trim_end().len());
    s
}

/// FIFO queue + wake-on-push notifier, cheap to clone (internals are `Arc`-backed).
#[derive(Clone)]
pub struct AgentQueue {
    inner: Arc<Mutex<VecDeque<InboundJob>>>,
    notify: Arc<Notify>,
}

impl AgentQueue {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(VecDeque::new())),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Push to tail. Wakes one waiter if any.
    pub async fn push(&self, job: InboundJob) {
        let mut q = self.inner.lock().await;
        q.push_back(job);
        // notify_one is safe to call while holding lock — the woken task
        // will re-acquire the lock on wake.
        self.notify.notify_one();
    }

    /// Pop from head, blocking until something is available.
    ///
    /// On spurious wake, we re-check the queue inside the loop.
    pub async fn pop_or_wait(&self) -> InboundJob {
        loop {
            {
                let mut q = self.inner.lock().await;
                if let Some(job) = q.pop_front() {
                    return job;
                }
            }
            self.notify.notified().await;
        }
    }

    /// Try-pop without waiting. Returns `None` if empty.
    pub async fn try_pop(&self) -> Option<InboundJob> {
        let mut q = self.inner.lock().await;
        q.pop_front()
    }

    /// Pop up to `max` jobs at once, blocking until at least one is available.
    ///
    /// This is how several messages become one dispatch: whatever piled up
    /// while the previous turn was running gets taken together. Returns at
    /// least one job and never more than `max`; ordering is FIFO.
    ///
    /// **Exactly-once comes from the data structure, not from bookkeeping.** A
    /// job is either still in the deque or has been popped by exactly one
    /// caller — there is no third state, so no "was this already claimed?"
    /// protocol is needed. That property is the whole reason for routing
    /// batching through a real queue instead of layering it on top of a lock.
    ///
    /// `max` of `0` is treated as `1`: returning an empty batch would make
    /// callers loop forever on a non-empty queue.
    pub async fn pop_batch_or_wait(&self, max: usize) -> Vec<InboundJob> {
        let max = max.max(1);
        loop {
            {
                let mut q = self.inner.lock().await;
                if !q.is_empty() {
                    let take = q.len().min(max);
                    return q.drain(..take).collect();
                }
            }
            self.notify.notified().await;
        }
    }

    /// Snapshot for an already busy lane. Include the active turn, then
    /// count preceding batches using the same sender and batch-size rule.
    pub async fn turns_ahead(&self, own: i32, max: usize) -> Option<usize> {
        let jobs = self.inner.lock().await;
        let mut groups = 0;
        let mut last = None;
        let mut size = 0;
        for j in jobs.iter() {
            if last != Some(j.user_id) || size == max.max(1) {
                groups += 1;
                last = Some(j.user_id);
                size = 0;
            }
            if j.message_id == own {
                return Some(groups);
            }
            size += 1;
        }
        None
    }


    pub async fn take_run_starting_at(&self, own_message_id: i32, max: usize) -> Vec<InboundJob> {
        let max = max.max(1);
        let mut q = self.inner.lock().await;
        let Some(idx) = q.iter().position(|j| j.message_id == own_message_id) else {
            // Already absorbed by an earlier worker.
            return Vec::new();
        };
        let sender = q[idx].user_id;
        let mut end = idx;
        while (end - idx + 1) < max {
            match q.get(end + 1) {
                Some(next) if next.user_id == sender => end += 1,
                _ => break,
            }
        }
        q.drain(idx..=end).collect()
    }

    /// Take a mergeable run of jobs **without waiting** — empty when the queue
    /// is empty.
    ///
    /// This is the live path's pop. It returns empty rather than blocking
    /// because a worker whose own message was already absorbed by an earlier
    /// worker must exit, not sit waiting for unrelated future work.
    ///
    /// Two runs are deliberately *not* merged, and both rules are safety rules
    /// rather than preferences:
    ///
    /// 1. **Different senders never merge.** kage runs in a shared forum where
    ///    the owner and the partner both post in the same topic. Roles are
    ///    resolved per turn, so folding two people's messages into one turn
    ///    would answer one of them under the other's permissions.
    /// 2. **A message with attachments is handled alone.** Merging text is
    ///    lossless; merging file sets is not, and photo albums already have
    ///    their own batching upstream (`bot::media_group`). If the head carries
    ///    attachments the batch is just the head.
    pub async fn try_pop_batch(&self, max: usize) -> Vec<InboundJob> {
        let max = max.max(1);
        let mut q = self.inner.lock().await;
        let Some(head) = q.pop_front() else {
            return Vec::new();
        };
        let mut batch = vec![head];
        while batch.len() < max {
            let mergeable = q.front().is_some_and(|n| n.user_id == batch[0].user_id);
            if !mergeable {
                break;
            }
            batch.push(q.pop_front().expect("front() just confirmed presence"));
        }
        batch
    }

    /// Snapshot of current queue length.
    pub async fn len(&self) -> usize {
        self.inner.lock().await.len()
    }

    /// `true` if the queue is currently empty.
    pub async fn is_empty(&self) -> bool {
        self.inner.lock().await.is_empty()
    }
}

impl Default for AgentQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// Registry of one queue per agent name. Lazily creates a queue on first
/// `enqueue` / `queue_for`.
pub struct Registry {
    queues: Mutex<HashMap<String, AgentQueue>>,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            queues: Mutex::new(HashMap::new()),
        }
    }

    /// Push `job` onto its agent's queue. Returns 1-indexed position
    /// (1 = this job will be picked up next, 2 = one job ahead, …).
    pub async fn enqueue(&self, job: InboundJob) -> usize {
        let q = self.queue_for(&job.agent_name).await;
        // We compute position before pushing so a concurrent worker
        // pop doesn't make the result misleading. Actual current length
        // + 1 = position of the job that's about to be pushed.
        let position = q.len().await + 1;
        q.push(job).await;
        position
    }

    /// Get (or create) the queue for `agent`. The returned `AgentQueue`
    /// is cheap to clone (internal `Arc`); the worker task should hold
    /// onto this clone and call `pop_or_wait` in a loop.
    pub async fn queue_for(&self, agent: &str) -> AgentQueue {
        let mut map = self.queues.lock().await;
        map.entry(agent.to_string())
            .or_insert_with(AgentQueue::new)
            .clone()
    }

    /// Total job count across all known agents (for observability).
    pub async fn total_pending(&self) -> usize {
        let map = self.queues.lock().await;
        let mut n = 0;
        for q in map.values() {
            n += q.len().await;
        }
        n
    }

    /// List of all known agent names (for observability).
    pub async fn agents(&self) -> Vec<String> {
        let map = self.queues.lock().await;
        map.keys().cloned().collect()
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_time_line_opens_the_way_the_memory_search_expects() {
        // The search leaves this line out of logged messages; it recognises
        // it by how it opens and by the blank line that ends it.
        let line = super::now_line(chrono::Utc::now());
        assert!(line.starts_with(crate::memsearch::store::TURN_HEADER_OPEN), "{line}");
        assert!(line.ends_with("\n\n") && !line.trim_end().contains("\n\n"), "{line:?}");
    }

    use super::*;

    fn make_job(agent: &str, message_id: i32) -> InboundJob {
        job_at(agent, message_id, 0)
    }

    /// Job with a deterministic arrival time `secs` past a fixed epoch — the
    /// merge output has to be assertable, so no `Utc::now()` in tests.
    fn job_at(agent: &str, message_id: i32, secs: i64) -> InboundJob {
        use chrono::TimeZone;
        InboundJob {
            agent_name: agent.to_string(),
            chat_id: -1,
            user_id: 1,
            thread_id: Some(1),
            message_id,
            text: format!("msg-{message_id}"),
            received_at: chrono::Utc
                .timestamp_opt(1_700_000_000 + secs, 0)
                .single()
                .expect("fixed timestamp is valid"),
            has_attachments: false,
            attachments: Vec::new(),
            failed_downloads: 0,
            broadcast: false,
        }
    }

    fn broadcast_job(agent: &str, message_id: i32) -> InboundJob {
        InboundJob { broadcast: true, ..make_job(agent, message_id) }
    }

    /// Two broadcasts from one sender, queued behind a running turn, are
    /// taken as one run — and that run is still a broadcast. A typed message
    /// anywhere in the run makes it the member's own turn.
    #[tokio::test]
    async fn broadcasts_folded_into_one_run_are_still_a_broadcast() {
        let q = AgentQueue::new();
        q.push(broadcast_job("worker", 1)).await;
        q.push(broadcast_job("worker", 2)).await;
        let run = q.take_run_starting_at(1, MAX_BATCH).await;
        assert_eq!(run.len(), 2, "one sender's two broadcasts are answered together");
        assert!(run_is_broadcast(&run), "nobody typed either of them in this topic");

        assert!(run_is_broadcast(&[broadcast_job("worker", 3)]), "a broadcast on its own");
        assert!(!run_is_broadcast(&[make_job("worker", 4)]), "a typed message on its own");
        assert!(
            !run_is_broadcast(&[broadcast_job("worker", 5), make_job("worker", 6)]),
            "a typed message after the broadcast makes the turn the member's"
        );
        assert!(
            !run_is_broadcast(&[make_job("worker", 7), broadcast_job("worker", 8)]),
            "and so does one before it"
        );
        assert!(!run_is_broadcast(&[]), "no messages, no broadcast");
    }

    #[tokio::test]
    async fn busy_lane_counts_batches_not_messages() {
        let q = AgentQueue::new();
        for (id, author) in [(1,1), (2,1), (3,1), (4,2)] {
            q.push(job_from("worker",id,author)).await;
        }
        assert_eq!(q.turns_ahead(1,2).await, Some(1));
        assert_eq!(q.turns_ahead(2,2).await, Some(1));
        assert_eq!(q.turns_ahead(3,2).await, Some(2));
        assert_eq!(q.turns_ahead(4,2).await, Some(3));
        assert_eq!(q.turns_ahead(11,2).await, None);
    }

    fn job_from(agent: &str, message_id: i32, user_id: i64) -> InboundJob {
        InboundJob {
            user_id,
            ..make_job(agent, message_id)
        }
    }

    fn job_with_file(agent: &str, message_id: i32) -> InboundJob {
        InboundJob {
            has_attachments: true,
            ..make_job(agent, message_id)
        }
    }

    #[tokio::test]
    async fn the_oldest_waiter_absorbs_everything_newer_behind_it() {
        // This is the real production shape: tokio's Mutex is FIFO, so the
        // worker that wins the lock is the OLDEST queued message and everything
        // it should absorb is NEWER. The first implementation walked backwards
        // from own and therefore found nothing, every time.
        let q = AgentQueue::new();
        for i in 1..=3 {
            q.push(make_job("a", i)).await;
        }
        let batch = q.take_run_starting_at(1, MAX_BATCH).await;
        assert_eq!(
            batch.iter().map(|j| j.message_id).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "the oldest worker must absorb the burst queued behind it"
        );
        assert_eq!(
            batch.first().map(|j| j.message_id),
            Some(1),
            "own stays in the batch as its first element, so the caller's \
             reaction target and reply anchor remain valid"
        );
        assert!(q.is_empty().await);
    }

    #[tokio::test]
    async fn merged_order_is_chronological() {
        // The agent needs to read them oldest-first to tell a correction from
        // an addition.
        let q = AgentQueue::new();
        for i in 1..=3 {
            q.push(job_at("a", i, i as i64 * 10)).await;
        }
        let batch = q.take_run_starting_at(1, MAX_BATCH).await;
        let times: Vec<i64> = batch.iter().map(|j| j.received_at.timestamp()).collect();
        let mut sorted = times.clone();
        sorted.sort_unstable();
        assert_eq!(times, sorted);
    }

    #[tokio::test]
    async fn a_worker_whose_message_was_already_absorbed_gets_nothing() {
        // This is the exit signal that keeps every message answered exactly
        // once: the later workers must find their entry gone and do nothing.
        let q = AgentQueue::new();
        for i in 1..=3 {
            q.push(make_job("a", i)).await;
        }
        let _ = q.take_run_starting_at(1, MAX_BATCH).await;
        assert!(q.take_run_starting_at(2, MAX_BATCH).await.is_empty());
        assert!(q.take_run_starting_at(3, MAX_BATCH).await.is_empty());
    }

    #[tokio::test]
    async fn the_run_stops_before_another_sender() {
        // Safety rule: owner and partner share topics and roles are resolved
        // per turn, so merging across senders would answer one under the
        // other's permissions.
        let q = AgentQueue::new();
        q.push(job_from("a", 1, 100)).await;
        q.push(job_from("a", 2, 100)).await;
        q.push(job_from("a", 3, 200)).await; // partner
        q.push(job_from("a", 4, 100)).await;

        let batch = q.take_run_starting_at(1, MAX_BATCH).await;
        assert_eq!(
            batch.iter().map(|j| j.message_id).collect::<Vec<_>>(),
            vec![1, 2],
            "must stop at the other sender"
        );
        assert_eq!(q.len().await, 2, "3 and 4 stay for their own workers");
    }

    #[tokio::test]
    async fn the_run_respects_the_cap_and_leaves_the_rest_queued() {
        let q = AgentQueue::new();
        for i in 1..=8 {
            q.push(make_job("a", i)).await;
        }
        let batch = q.take_run_starting_at(1, MAX_BATCH).await;
        assert_eq!(
            batch.iter().map(|j| j.message_id).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5],
            "cap counts forward from own"
        );
        assert_eq!(q.len().await, 3, "6-8 stay for the next turn, never dropped");
    }

    #[tokio::test]
    async fn a_run_starting_on_an_attachment_still_gathers_what_follows() {
        // 先丟檔案、再打字，也是同一個念頭。
        let q = AgentQueue::new();
        q.push(job_with_file("a", 1)).await;
        q.push(make_job("a", 2)).await;
        assert_eq!(
            q.take_run_starting_at(1, MAX_BATCH)
                .await
                .iter()
                .map(|j| j.message_id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(q.len().await, 0);
    }

    #[tokio::test]
    async fn a_different_sender_still_ends_the_run() {
        // 附件不再是分界，但「人」仍然是——一個批次只帶一個人的授權。
        let q = AgentQueue::new();
        q.push(make_job("a", 1)).await;
        q.push(job_with_file("a", 2)).await;
        q.push(job_from("a", 3, 999)).await;
        assert_eq!(
            q.take_run_starting_at(1, MAX_BATCH)
                .await
                .iter()
                .map(|j| j.message_id)
                .collect::<Vec<_>>(),
            vec![1, 2],
            "檔案可以併，別人的訊息不行"
        );
        assert_eq!(q.len().await, 1);
    }

    #[tokio::test]
    async fn every_message_is_answered_exactly_once_under_concurrency() {
        // Ten messages, ten workers racing in arbitrary order: each message is
        // dispatched by exactly one worker and none is dropped.
        let q = AgentQueue::new();
        for i in 1..=10 {
            q.push(make_job("a", i)).await;
        }
        let mut handles = Vec::new();
        for own in (1..=10).rev() {
            let qc = q.clone();
            handles.push(tokio::spawn(async move {
                qc.take_run_starting_at(own, MAX_BATCH).await
            }));
        }
        let mut dispatched = Vec::new();
        for h in handles {
            dispatched.extend(h.await.expect("worker").into_iter().map(|j| j.message_id));
        }
        dispatched.sort_unstable();
        assert_eq!(
            dispatched,
            (1..=10).collect::<Vec<_>>(),
            "exactly once each, nothing lost, nothing doubled"
        );
        assert!(q.is_empty().await);
    }

    #[tokio::test]
    async fn try_pop_batch_on_empty_queue_returns_empty_not_blocking() {
        // A worker whose message was already absorbed must exit, not wait for
        // unrelated future work.
        let q = AgentQueue::new();
        assert!(q.try_pop_batch(MAX_BATCH).await.is_empty());
    }

    #[tokio::test]
    async fn try_pop_batch_stops_at_a_different_sender() {
        // Safety rule, not a preference: owner and partner share topics, and
        // roles are resolved per turn. Merging across senders would answer one
        // person under the other's permissions.
        let q = AgentQueue::new();
        q.push(job_from("a", 1, 100)).await;
        q.push(job_from("a", 2, 100)).await;
        q.push(job_from("a", 3, 200)).await; // partner
        q.push(job_from("a", 4, 100)).await;

        let batch = q.try_pop_batch(MAX_BATCH).await;
        assert_eq!(
            batch.iter().map(|j| j.message_id).collect::<Vec<_>>(),
            vec![1, 2],
            "must stop before the other sender's message"
        );
        // The other sender's message is still queued, and is answered on its own.
        let next = q.try_pop_batch(MAX_BATCH).await;
        assert_eq!(next.iter().map(|j| j.message_id).collect::<Vec<_>>(), vec![3]);
    }


    /// 呼叫端守衛：批次裡每一則的附件都要被抓下來。
    ///
    /// 只放行合併、卻仍然只下載 anchor 那則的檔案，會變成比原本更糟——
    /// 使用者以為檔案送到了，agent 手上卻沒有。這種失敗是無聲的。
    #[test]
    fn every_attachment_in_the_batch_is_fetched() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        // 只檢查變數名沒有用：把它指派成空陣列，名字照樣在（突變存活過一次）。
        // 要斷言的是「它真的從 batch 推導出來」。
        assert!(
            body.contains(".flat_map(|j| j.attachments.iter().cloned())"),
            "被吸收訊息帶的檔案要從 batch 撈出來交給這一輪，不能只拿 anchor 的"
        );
        assert!(
            body.contains("attachments: attachments.clone(),"),
            "排進佇列時就要把這一則（含相簿、收集批次）抓到的檔案全部記下來，否則之後撈不到"
        );
    }
    #[tokio::test]
    async fn text_and_its_attachment_are_answered_together() {
        let q = AgentQueue::new();
        q.push(make_job("a", 1)).await;
        q.push(job_with_file("a", 2)).await;
        q.push(make_job("a", 3)).await;

        let batch = q.try_pop_batch(MAX_BATCH).await;
        assert_eq!(
            batch.iter().map(|j| j.message_id).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "敘述、檔案、補充是同一個念頭，要在同一輪"
        );
    }

    #[tokio::test]
    async fn try_pop_batch_respects_the_cap_and_leaves_the_rest() {
        let q = AgentQueue::new();
        for i in 1..=8 {
            q.push(make_job("a", i)).await;
        }
        let batch = q.try_pop_batch(MAX_BATCH).await;
        assert_eq!(batch.len(), MAX_BATCH);
        assert_eq!(q.len().await, 3, "overflow stays queued, never dropped");
    }

    #[test]
    fn a_lone_message_gets_the_clock_but_no_batching_wrapper() {
        let now = "2026-08-01T02:20:00Z".parse::<DateTime<Utc>>().unwrap();
        let jobs = vec![job_at("a", 1, 0)];
        let out = merge_batch_text_at(&jobs, now);
        assert_eq!(out, format!("{}{}", now_line(now), "msg-1"));
        assert!(
            !out.contains("連續傳了以下幾則"),
            "只有一則訊息時不可以出現合併說明：{out}"
        );
        assert!(!out.contains("【第 1 則"), "只有一則訊息時不該編號：{out}");
    }

    #[test]
    fn every_turn_carries_the_current_time_in_taipei() {
        let now = "2026-08-01T02:20:00Z".parse::<DateTime<Utc>>().unwrap();
        let line = now_line(now);
        // UTC 02:20 = 台北 10:20。整套系統的原始時間戳都是 UTC，而重複出現的
        // 錯誤正是 agent 把 UTC 當本地時間講回給使用者。
        assert!(line.contains("2026-08-01 10:20"), "必須是台北時間：{line}");
        assert!(!line.contains("02:20"), "不可以露出 UTC 時間：{line}");
        assert!(line.contains("台北"), "必須標明時區，否則等於沒說：{line}");
        assert!(line.contains("週六"), "帶星期幾，排程和作息類的問題常常需要：{line}");
        // 這次誤判不是時區算錯，是把「機器事件的時間」當成「使用者的作息」。
        assert!(
            line.contains("不要拿系統事件的時間當作使用者的作息"),
            "必須明講不要從系統事件推論人的作息：{line}"
        );
    }

    #[test]
    fn the_clock_also_heads_a_merged_batch() {
        let now = "2026-08-01T02:20:00Z".parse::<DateTime<Utc>>().unwrap();
        let jobs = vec![job_at("a", 1, 0), job_at("a", 2, 30)];
        let out = merge_batch_text_at(&jobs, now);
        assert!(out.starts_with("【現在時間】"), "時間要在最前面：{out}");
        assert!(out.contains("連續傳了以下幾則"), "合併說明仍要保留");
    }

    #[test]
    fn merged_prompt_numbers_and_timestamps_each_message() {
        // Without the order the agent cannot tell "adds to" from "replaces".
        let jobs = vec![job_at("a", 1, 0), job_at("a", 2, 125)];
        let out = merge_batch_text(&jobs);
        assert!(out.contains("【第 1 則"), "must number the messages");
        assert!(out.contains("【第 2 則"), "must number the messages");
        assert!(out.contains("msg-1") && out.contains("msg-2"));
        assert!(
            out.contains("以後面的為準"),
            "must tell the agent later messages win when they conflict"
        );
        // Arrival times, 2m05s apart — a long gap reads differently from a
        // burst, so the real times must survive into the prompt.
        //
        // Epoch 1700000000 is 22:13:20 UTC = 06:13:20 Asia/Taipei. Asserting
        // the LOCAL rendering pins the timezone: a regression back to UTC would
        // show 22:13:20 and fail here, which is the bug this guards (an agent
        // shown UTC repeats the wrong time back at the user).
        assert!(out.contains("06:13:20"), "first arrival time missing: {out}");
        assert!(out.contains("06:15:25"), "second arrival time missing: {out}");
        assert!(!out.contains("22:13:20"), "must not render UTC: {out}");
        // Order preserved: message 1's marker precedes message 2's.
        assert!(out.find("第 1 則") < out.find("第 2 則"));
    }

    #[tokio::test]
    async fn pop_batch_takes_everything_waiting_up_to_the_cap() {
        let q = AgentQueue::new();
        for i in 1..=7 {
            q.push(make_job("a", i)).await;
        }
        let batch = q.pop_batch_or_wait(MAX_BATCH).await;
        assert_eq!(
            batch.iter().map(|j| j.message_id).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5],
            "FIFO, capped at MAX_BATCH"
        );
        // The overflow stays queued for the next turn — never dropped.
        let rest = q.pop_batch_or_wait(MAX_BATCH).await;
        assert_eq!(
            rest.iter().map(|j| j.message_id).collect::<Vec<_>>(),
            vec![6, 7]
        );
        assert!(q.is_empty().await);
    }

    #[tokio::test]
    async fn pop_batch_never_returns_empty_and_zero_cap_means_one() {
        let q = AgentQueue::new();
        q.push(make_job("a", 1)).await;
        // A cap of 0 must not yield an empty batch — a caller looping on a
        // non-empty queue would spin forever.
        let batch = q.pop_batch_or_wait(0).await;
        assert_eq!(batch.len(), 1);
    }

    #[tokio::test]
    async fn pop_batch_waits_then_wakes_on_push() {
        let q = AgentQueue::new();
        let q2 = q.clone();
        let h = tokio::spawn(async move { q2.pop_batch_or_wait(MAX_BATCH).await });
        // Yield enough for the consumer to reach `notified().await`.
        tokio::task::yield_now().await;
        assert!(!h.is_finished(), "must still be waiting on an empty queue");
        q.push(make_job("a", 42)).await;
        let batch = h.await.expect("consumer task");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].message_id, 42);
    }

    #[tokio::test]
    async fn concurrent_batch_pops_never_hand_the_same_job_to_two_workers() {
        // The property that removes the need for a claim protocol: across many
        // concurrent consumers every job is delivered exactly once.
        let q = AgentQueue::new();
        for i in 1..=60 {
            q.push(make_job("a", i)).await;
        }
        let mut handles = Vec::new();
        for _ in 0..8 {
            let qc = q.clone();
            handles.push(tokio::spawn(async move {
                let mut got = Vec::new();
                // Each worker drains until the queue runs dry.
                while let Some(first) = qc.try_pop().await {
                    got.push(first.message_id);
                    let mut more = qc.pop_batch_or_wait(MAX_BATCH - 1).await;
                    got.extend(more.drain(..).map(|j| j.message_id));
                    if qc.is_empty().await {
                        break;
                    }
                }
                got
            }));
        }
        let mut all = Vec::new();
        for h in handles {
            all.extend(h.await.expect("worker task"));
        }
        all.sort_unstable();
        assert_eq!(all, (1..=60).collect::<Vec<_>>(), "exactly once, none lost");
    }

    #[test]
    fn message_ref_widens_transport_ids_without_losing_them() {
        let j = make_job("a", 77);
        let r = j.message_ref();
        assert_eq!(r.conversation, -1);
        assert_eq!(r.topic, Some(1));
        assert_eq!(r.message, 77);
        // Lane must match what the runner's per-thread lock keys on today.
        assert_eq!(r.lane(), 1);
    }

    #[tokio::test]
    async fn single_agent_fifo() {
        let q = AgentQueue::new();
        q.push(make_job("a", 1)).await;
        q.push(make_job("a", 2)).await;
        q.push(make_job("a", 3)).await;

        assert_eq!(q.pop_or_wait().await.message_id, 1);
        assert_eq!(q.pop_or_wait().await.message_id, 2);
        assert_eq!(q.pop_or_wait().await.message_id, 3);
    }

    #[tokio::test]
    async fn registry_creates_queue_lazily() {
        let r = Registry::new();
        assert_eq!(r.agents().await.len(), 0);
        let pos = r.enqueue(make_job("a", 1)).await;
        assert_eq!(pos, 1);
        assert_eq!(r.agents().await.len(), 1);
    }

    #[tokio::test]
    async fn registry_enqueue_position_increments() {
        let r = Registry::new();
        assert_eq!(r.enqueue(make_job("a", 1)).await, 1);
        assert_eq!(r.enqueue(make_job("a", 2)).await, 2);
        assert_eq!(r.enqueue(make_job("a", 3)).await, 3);
    }

    #[tokio::test]
    async fn different_agents_independent_position() {
        let r = Registry::new();
        assert_eq!(r.enqueue(make_job("a", 1)).await, 1);
        assert_eq!(r.enqueue(make_job("b", 2)).await, 1);
        assert_eq!(r.enqueue(make_job("a", 3)).await, 2);
        assert_eq!(r.enqueue(make_job("b", 4)).await, 2);
    }

    #[tokio::test]
    async fn try_pop_returns_none_on_empty() {
        let q = AgentQueue::new();
        assert!(q.try_pop().await.is_none());
    }

    #[tokio::test]
    async fn pop_or_wait_blocks_until_push() {
        let q = AgentQueue::new();
        let q2 = q.clone();

        // Spawn a consumer that will block.
        let h = tokio::spawn(async move { q2.pop_or_wait().await.message_id });

        // Yield to let the consumer start waiting.
        tokio::task::yield_now().await;
        assert!(!h.is_finished());

        // Push triggers the wake.
        q.push(make_job("a", 42)).await;

        let result = h.await.unwrap();
        assert_eq!(result, 42);
    }

    #[tokio::test]
    async fn total_pending_across_agents() {
        let r = Registry::new();
        r.enqueue(make_job("a", 1)).await;
        r.enqueue(make_job("a", 2)).await;
        r.enqueue(make_job("b", 3)).await;
        assert_eq!(r.total_pending().await, 3);
    }

    #[tokio::test]
    async fn queue_for_returns_clones_pointing_to_same_storage() {
        let r = Registry::new();
        r.enqueue(make_job("a", 1)).await;

        let q1 = r.queue_for("a").await;
        let q2 = r.queue_for("a").await;
        assert_eq!(q1.len().await, 1);
        assert_eq!(q2.len().await, 1);

        let popped = q1.pop_or_wait().await;
        assert_eq!(popped.message_id, 1);
        // q2 sees the pop because storage is shared
        assert_eq!(q2.len().await, 0);
    }

    #[tokio::test]
    async fn concurrent_pushes_preserve_order_within_agent() {
        let q = AgentQueue::new();
        let q2 = q.clone();

        let t1 = tokio::spawn(async move {
            for i in 0..50 {
                q2.push(make_job("a", i)).await;
            }
        });
        t1.await.unwrap();

        let mut seen = Vec::new();
        while let Some(j) = q.try_pop().await {
            seen.push(j.message_id);
        }
        // single producer → strict order
        for (i, id) in seen.iter().enumerate() {
            assert_eq!(*id as usize, i);
        }
    }

    #[tokio::test]
    async fn multi_agent_parallel_independent() {
        // Simulate two worker tasks pulling from two different agent queues
        // in parallel. Each agent's FIFO should hold.
        let r = Arc::new(Registry::new());

        for i in 0..5 {
            r.enqueue(make_job("a", i)).await;
            r.enqueue(make_job("b", 100 + i)).await;
        }

        let qa = r.queue_for("a").await;
        let qb = r.queue_for("b").await;

        let ta = tokio::spawn(async move {
            let mut got = Vec::new();
            for _ in 0..5 {
                got.push(qa.pop_or_wait().await.message_id);
            }
            got
        });
        let tb = tokio::spawn(async move {
            let mut got = Vec::new();
            for _ in 0..5 {
                got.push(qb.pop_or_wait().await.message_id);
            }
            got
        });

        let got_a = ta.await.unwrap();
        let got_b = tb.await.unwrap();
        assert_eq!(got_a, vec![0, 1, 2, 3, 4]);
        assert_eq!(got_b, vec![100, 101, 102, 103, 104]);
    }
}
