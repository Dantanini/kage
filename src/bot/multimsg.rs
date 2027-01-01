
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, SubsecRound, Utc};
use serde::{Deserialize, Serialize};

pub const IDLE_TIMEOUT: Duration = Duration::minutes(10);

/// Quiet time after the last collected message before the card is moved to
/// the bottom of the chat. A burst of messages (fast typing, a multi-message
/// forward) moves it once, not once per message, to stay clear of Telegram's
/// rate limits.
pub const CARD_BOTTOM_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(1500);

/// Trailing debounce for moving the collection card to the bottom.
///
/// Pure state with an injected clock (time since an arbitrary origin), so the
/// timing is testable without sleeping. Each collected message calls
/// [`touch`](Self::touch); a timer scheduled after every touch later calls
/// [`take_if_due`](Self::take_if_due), which is true for exactly one timer per
/// burst: the one that wakes at least [`CARD_BOTTOM_DEBOUNCE`] after the last
/// touch.
#[derive(Debug, Default)]
pub struct CardBottomDebounce {
    last_touch: HashMap<i64, std::time::Duration>,
}

impl CardBottomDebounce {
    /// A message was just collected on `lane`.
    pub fn touch(&mut self, lane: i64, now: std::time::Duration) {
        self.last_touch.insert(lane, now);
    }

    /// True (once) when the lane has been quiet for the full debounce.
    pub fn take_if_due(&mut self, lane: i64, now: std::time::Duration) -> bool {
        match self.last_touch.get(&lane) {
            Some(&t) if now.saturating_sub(t) >= CARD_BOTTOM_DEBOUNCE => {
                self.last_touch.remove(&lane);
                true
            }
            _ => false,
        }
    }
}

/// Process-wide debounce state, keyed by lane.
fn card_debounce() -> &'static std::sync::Mutex<CardBottomDebounce> {
    static STATE: std::sync::OnceLock<std::sync::Mutex<CardBottomDebounce>> =
        std::sync::OnceLock::new();
    STATE.get_or_init(Default::default)
}

fn card_clock() -> std::time::Duration {
    static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    ORIGIN.get_or_init(std::time::Instant::now).elapsed()
}

/// Record a collected message on `lane` (real clock).
pub fn card_bottom_touch(lane: i64) {
    if let Ok(mut d) = card_debounce().lock() {
        d.touch(lane, card_clock());
    }
}

/// Whether the card should be moved now (real clock).
pub fn card_bottom_due(lane: i64) -> bool {
    card_debounce()
        .lock()
        .map(|mut d| d.take_if_due(lane, card_clock()))
        .unwrap_or(false)
}

pub const MAX_MESSAGES: usize = 30;

/// One message held back from dispatch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CollectedMessage {
    pub message_id: i32,
    pub text: String,
    pub attachment_file_ids: Vec<String>,
    pub received_at: DateTime<Utc>,
    /// Telegram's `edit_date` (unix seconds) of the text held here: `0` for an
    /// original message, the edit's own date once an edit was absorbed. It is
    /// the version of the text, stored with the text, so an older edit that
    /// arrives after a newer one was applied is recognised as older — across
    /// restarts too, since it lives in the session file.
    ///
    /// `default`: session files written before this field existed hold
    /// originals only.
    #[serde(default)]
    pub edited_at: i64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum Mode {
    /// `/multimsg` — opened and closed by the user.
    #[default]
    Explicit,
    /// Debounce — opened by any plain message, closed by quiet.
    Implicit,
}

/// What [`MultiMsgStore::replace_message_text_implicit`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceOutcome {
    /// The text was replaced and the quiet clock pushed forward.
    Replaced,
    /// A newer edit of the same message is already held; nothing changed.
    Stale,
    /// No open batch, or the message is not in it.
    Missed,
}

/// An open collection on one lane.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Session {
    /// Thread id, or chat id when the chat has no topics — the same key the
    /// rest of kage serialises on.
    pub lane: i64,
    /// See [`Mode`]. `#[serde(default)]` so files that predate the implicit
    /// debounce still load — failing to read them would make a restart
    /// silently eat a half-typed batch, the exact loss this module exists
    /// to prevent.
    #[serde(default)]
    pub mode: Mode,
    /// Chat the collection lives in. Stored separately from `lane` because a
    /// forum thread's lane is its thread id, and the timeout sweeper has no
    /// incoming message to read the chat from.
    pub chat_id: i64,
    /// Forum thread, when there is one. Same reason.
    pub thread_id: Option<i32>,
    /// Who opened it. Only this person's messages are collected: a batch
    /// carries one authorisation, and absorbing someone else's message would
    /// answer it with the opener's permissions. The automatic batcher has the
    /// same rule for the same reason.
    pub user_id: i64,
    pub started_at: DateTime<Utc>,
    /// Last time a message arrived; the idle clock runs from here.
    pub last_activity: DateTime<Utc>,
    /// The single button message the adapter keeps at the bottom of the chat.
    pub prompt_message_id: Option<i32>,
    pub messages: Vec<CollectedMessage>,
}

impl Session {
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        now - self.last_activity >= IDLE_TIMEOUT
    }

    pub fn store_key(&self) -> String {
        match self.mode {
            Mode::Explicit => self.lane.to_string(),
            Mode::Implicit => implicit_key(self.lane, self.user_id),
        }
    }

    /// Quiet long enough for the implicit debounce to close the batch.
    ///
    /// Every new message (and every edit) pushes `last_activity` forward,
    /// so a sleeper that wakes after more activity arrived sees `false`
    /// and stands down — the newest activity has its own sleeper. This is
    /// the whole no-double-dispatch story for the happy path; the close
    /// mutex covers the rest.
    pub fn is_quiet(&self, now: DateTime<Utc>, debounce_seconds: u64) -> bool {
        now - self.last_activity >= Duration::seconds(debounce_seconds as i64)
    }

    /// Kick one message out of the batch.
    ///
    /// Used at close time when the deletion probe finds the message gone
    /// from Telegram (§1 加值：視窗內刪除→踢出批次). Answering a deleted
    /// message is the「孤兒回覆」bug this exists to fix. Returns whether
    /// anything was actually removed, so a caller cannot silently count a
    /// kick that never happened.
    pub fn remove_message(&mut self, message_id: i32) -> bool {
        let before = self.messages.len();
        self.messages.retain(|m| m.message_id != message_id);
        self.messages.len() != before
    }
}

/// The implicit store key: `<lane>-u<user>`.
///
/// A lane is an `i64` (possibly negative); the `-u` infix cannot appear in
/// any explicit key, so the two namespaces cannot collide on disk.
pub fn implicit_key(lane: i64, user_id: i64) -> String {
    format!("{lane}-u{user_id}")
}

/// `routing.debounce_seconds` as a sleep window.
///
/// `None` means **the feature is off**, not "a zero-second window": every
/// entry point (message hook, media-group tail, edited-message branch,
/// startup respawn) must check this before touching the implicit store, so
/// `debounce_seconds: 0` restores today's dispatch-on-arrival behaviour
/// exactly.
pub fn debounce_window(debounce_seconds: u64) -> Option<std::time::Duration> {
    match debounce_seconds {
        0 => None,
        s => Some(std::time::Duration::from_secs(s)),
    }
}

/// Text + attachment `file_id`s for an implicit close.
///
/// The 99% case is one message that just sat quiet for five seconds. It
/// must dispatch EXACTLY as it did before this feature existed — original
/// text (mention preamble already applied by the hook's position), original
/// attachments, no 「合併」 header. The merger only earns its keep when
/// there is really a batch to tell apart, or when a kick changed the batch
/// (the numbering then shows the agent what it is actually answering).
pub fn implicit_dispatch_payload(s: &Session, kicked: usize) -> (String, Vec<String>) {
    if s.messages.len() == 1 && kicked == 0 {
        let only = &s.messages[0];
        (only.text.clone(), only.attachment_file_ids.clone())
    } else {
        (merge_for_dispatch(s), merged_attachments(s))
    }
}

/// What `collect` decided about one incoming message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Collected {
    /// Held back. `count` messages so far.
    Held { count: usize },
    /// At [`MAX_MESSAGES`] — held, but nothing more will be.
    HeldAtCap { count: usize },
    /// No open session on this lane, or it belongs to someone else. Dispatch
    /// normally.
    PassThrough,
    /// The open collection went idle past [`IDLE_TIMEOUT`]. The caller should
    /// send what it holds, then handle this message on its own.
    Expired,
}

/// What `offer_implicit` decided about one plain message.
///
/// Narrower than [`Collected`] on purpose: an implicit batch has no
/// pass-through (no session → open one), no other-owner case (the key
/// contains the user), and no expiry answer (a stale batch is revived and
/// rides along — dropping it would eat typed work).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImplicitOffer {
    /// Held; the caller should (re)arm a quiet-check for `debounce_seconds`
    /// from now.
    Held { count: usize },
    /// This message made the batch hit [`MAX_MESSAGES`]. §1 行為表: implicit
    /// does not hold at the cap — the caller must close and dispatch NOW,
    /// and the next message opens a fresh batch. A rapid-fire sender never
    /// goes idle, so this cap is the only thing standing between kage and
    /// an unbounded batch (歸因: 是 MAX_MESSAGES 堵的連發洞, 不是 IDLE_TIMEOUT).
    CapReached { count: usize },
}

/// What `start` decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Started {
    /// A fresh session is open.
    Fresh,
    /// One was already open with `count` messages. Deliberately NOT reset:
    /// re-issuing the command by reflex would otherwise discard everything
    /// typed so far with no way back. The adapter asks first.
    AlreadyOpen { count: usize },
}

/// Serialises the load-modify-save steps that touch the same session file
/// from different tasks (a message being collected while the background card
/// move records the new card's id): without it the later writer puts back its
/// stale copy and the other change is lost.
static SESSION_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn session_write_guard() -> std::sync::MutexGuard<'static, ()> {
    SESSION_WRITE.lock().unwrap_or_else(|p| p.into_inner())
}

/// Collections, keyed by lane, persisted under `<data_dir>/multimsg`.
#[derive(Clone, Debug)]
pub struct MultiMsgStore {
    dir: PathBuf,
}

impl MultiMsgStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("multimsg"),
        }
    }

    fn path(&self, lane: i64) -> PathBuf {
        self.path_key(&lane.to_string())
    }

    fn path_key(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    /// Open a collection, or report that one is already open.
    pub fn start(
        &self,
        lane: i64,
        chat_id: i64,
        thread_id: Option<i32>,
        user_id: i64,
        now: DateTime<Utc>,
    ) -> Started {
        if let Some(s) = self.load(lane) {
            if !s.is_expired(now) {
                return Started::AlreadyOpen {
                    count: s.messages.len(),
                };
            }
        }
        let s = Session {
            lane,
            mode: Mode::Explicit,
            chat_id,
            thread_id,
            user_id,
            started_at: now,
            last_activity: now,
            prompt_message_id: None,
            messages: Vec::new(),
        };
        self.save(&s);
        Started::Fresh
    }

    /// Offer a plain message to the implicit (debounce) batch for this
    /// lane × user, opening one when none is there.
    ///
    /// Differences from [`Self::collect`], all by the §1 行為表:
    /// - no session → open one (implicit 開單 = 第一則一般訊息自動開);
    /// - an expired batch is revived, not dropped or replaced — its owner
    ///   typed those messages, and every quiet-check that could have sent
    ///   them is gone, so the only non-lossy move is to merge and let the
    ///   fresh clock send everything together;
    /// - the cap does not hold: the message is still taken (losing it would
    ///   be worse than a 30-message dispatch) and the caller is told to
    ///   close immediately.
    #[allow(clippy::too_many_arguments)]
    pub fn offer_implicit(
        &self,
        lane: i64,
        chat_id: i64,
        thread_id: Option<i32>,
        user_id: i64,
        msg: CollectedMessage,
        now: DateTime<Utc>,
    ) -> ImplicitOffer {
        let _write = session_write_guard();
        let key = implicit_key(lane, user_id);
        let mut s = self.load_key(&key).unwrap_or(Session {
            lane,
            mode: Mode::Implicit,
            chat_id,
            thread_id,
            user_id,
            started_at: now,
            last_activity: now,
            prompt_message_id: None,
            messages: Vec::new(),
        });
        s.messages.push(msg);
        s.last_activity = now;
        let count = s.messages.len();
        self.save(&s);
        if count >= MAX_MESSAGES {
            ImplicitOffer::CapReached { count }
        } else {
            ImplicitOffer::Held { count }
        }
    }

    pub fn get_implicit(&self, lane: i64, user_id: i64) -> Option<Session> {
        self.load_key(&implicit_key(lane, user_id))
    }

    /// Close the implicit batch and hand back what it holds. Load-then-remove,
    /// so of two racing closers exactly one gets the session — the other gets
    /// `None` and must do nothing.
    pub fn finish_implicit(&self, lane: i64, user_id: i64) -> Option<Session> {
        self.finish_key(&implicit_key(lane, user_id))
    }

    /// [`Self::finish_key`] for a caller that already holds the session write
    /// guard (the guard is not re-entrant).
    fn finish_key_held(&self, key: &str) -> Option<Session> {
        let s = self.load_key(key)?;
        let _ = std::fs::remove_file(self.path_key(key));
        Some(s)
    }

    pub fn set_implicit_card(
        &self,
        lane: i64,
        user_id: i64,
        message_id: i32,
        now: DateTime<Utc>,
    ) -> bool {
        let _write = session_write_guard();
        let key = implicit_key(lane, user_id);
        let Some(mut s) = self.load_key(&key) else {
            return false;
        };
        s.prompt_message_id = Some(message_id);
        s.last_activity = now;
        self.save(&s);
        true
    }

    /// The open implicit batch whose card is `message_id`, if any.
    ///
    /// A button press carries only the card it sits on, so the batch — and
    /// its OWNER — has to be found from the card; the adapter then compares
    /// that owner with whoever pressed. Explicit cards never match: their
    /// buttons are a different set.
    pub fn find_implicit_by_card(&self, lane: i64, message_id: i32) -> Option<Session> {
        self.open_sessions().into_iter().find(|s| {
            s.mode == Mode::Implicit && s.lane == lane && s.prompt_message_id == Some(message_id)
        })
    }

    /// [`Self::finish`] by store key. The sweeper walks [`Self::open_sessions`],
    /// which yields both modes; removing an implicit session by its bare lane
    /// would hit the *explicit* file (or nothing) and leave the implicit batch
    /// swallowing forever.
    pub fn finish_key(&self, key: &str) -> Option<Session> {
        let _write = session_write_guard();
        self.finish_key_held(key)
    }

    /// Replace the text of one collected message in the implicit batch
    /// (§1 加值: 視窗內編輯→替換內容) and push the quiet clock forward — an
    /// edit means the author is still composing, so the countdown restarts.
    ///
    /// `Missed` when there is no open batch for this lane × user or the
    /// message is not in it; the caller treats that as "not ours" and leaves
    /// the edit alone (today's behaviour for every edited message).
    ///
    /// `edit_date` is the edit's Telegram `edit_date`. An edit older than the
    /// one already held for that message is `Stale` and changes nothing; an
    /// equal one is applied (two edits inside the same second can still land
    /// in reverse order — a known limit).
    pub fn replace_message_text_implicit(
        &self,
        lane: i64,
        user_id: i64,
        message_id: i32,
        new_text: &str,
        edit_date: i64,
        now: DateTime<Utc>,
    ) -> ReplaceOutcome {
        let _write = session_write_guard();
        let key = implicit_key(lane, user_id);
        let Some(mut s) = self.load_key(&key) else {
            return ReplaceOutcome::Missed;
        };
        let Some(m) = s.messages.iter_mut().find(|m| m.message_id == message_id) else {
            return ReplaceOutcome::Missed;
        };
        if edit_date < m.edited_at {
            return ReplaceOutcome::Stale;
        }
        m.text = new_text.to_string();
        m.edited_at = edit_date;
        s.last_activity = now;
        self.save(&s);
        ReplaceOutcome::Replaced
    }

    /// Discard whatever is open and start over. Only after the adapter has
    /// confirmed with the user.
    pub fn restart(
        &self,
        lane: i64,
        chat_id: i64,
        thread_id: Option<i32>,
        user_id: i64,
        now: DateTime<Utc>,
    ) {
        self.cancel(lane);
        self.start(lane, chat_id, thread_id, user_id, now);
    }

    pub fn upgrade_implicit_to_explicit(
        &self,
        lane: i64,
        user_id: i64,
        now: DateTime<Utc>,
    ) -> usize {
        // The whole merge under the write guard: a background card write
        // that loaded the explicit batch before the carried messages were
        // added would otherwise save its older copy over them.
        let _write = session_write_guard();
        if let Some(open) = self.load(lane) {
            if open.user_id != user_id {
                return 0;
            }
        }
        let Some(implicit) = self.finish_key_held(&implicit_key(lane, user_id)) else {
            return 0;
        };
        if implicit.messages.is_empty() {
            // Degenerate: `offer_implicit` never leaves an empty session, so
            // this can only be a stray file. It is gone now; with nothing to
            // carry, the explicit side must stay untouched.
            return 0;
        }
        let mut explicit = self.load(lane).unwrap_or(Session {
            lane,
            mode: Mode::Explicit,
            chat_id: implicit.chat_id,
            thread_id: implicit.thread_id,
            user_id,
            started_at: now,
            last_activity: now,
            prompt_message_id: None,
            messages: Vec::new(),
        });
        let carried = implicit.messages.len();
        // The debounce card rides along when the collection has no card of
        // its own: the 還沒說完 press edits it in place into the collecting
        // card, and the `/multimsg` command path's refresh deletes it before
        // posting a fresh one — either way it does not linger with a dead
        // button.
        if explicit.prompt_message_id.is_none() {
            explicit.prompt_message_id = implicit.prompt_message_id;
        }
        explicit.messages.extend(implicit.messages);
        explicit.last_activity = now;
        self.save(&explicit);
        carried
    }

    /// Offer a message to the collection.
    pub fn collect(
        &self,
        lane: i64,
        user_id: i64,
        msg: CollectedMessage,
        now: DateTime<Utc>,
    ) -> Collected {
        let _write = session_write_guard();
        let Some(mut s) = self.load(lane) else {
            return Collected::PassThrough;
        };
        if s.user_id != user_id {
            // Someone else in a shared topic. Their message is their own turn.
            return Collected::PassThrough;
        }
        if s.is_expired(now) {
            return Collected::Expired;
        }
        if s.messages.len() >= MAX_MESSAGES {
            return Collected::HeldAtCap {
                count: s.messages.len(),
            };
        }
        s.messages.push(msg);
        s.last_activity = now;
        let out = Collected::Held {
            count: s.messages.len(),
        };
        self.save(&s);
        out
    }

    /// Close the collection and hand back what it holds.
    pub fn finish(&self, lane: i64) -> Option<Session> {
        let _write = session_write_guard();
        let s = self.load(lane)?;
        let _ = std::fs::remove_file(self.path(lane));
        Some(s)
    }

    /// Takes the same guard as every load-modify-save writer: a background
    /// card write that loaded the session before this delete would otherwise
    /// save its stale copy back and revive the cancelled collection.
    pub fn cancel(&self, lane: i64) {
        let _write = session_write_guard();
        let _ = std::fs::remove_file(self.path(lane));
    }

    /// Identity of the open explicit batch (its start time). A late card or
    /// timer compares it to tell "my batch" from a newer one on the same lane.
    pub fn batch_id(&self, lane: i64) -> Option<DateTime<Utc>> {
        self.load(lane).map(|s| s.started_at)
    }

    /// [`Self::set_prompt_message`] only if the open batch is still `batch`.
    /// `false` otherwise: the caller's card belongs to a batch that is gone
    /// and must be removed.
    pub fn set_prompt_message_for_batch(
        &self,
        lane: i64,
        batch: Option<DateTime<Utc>>,
        message_id: i32,
    ) -> bool {
        let _write = session_write_guard();
        match self.load(lane) {
            Some(mut s) if Some(s.started_at) == batch => {
                s.prompt_message_id = Some(message_id);
                self.save(&s);
                true
            }
            _ => false,
        }
    }

    /// Record the id of the button message so the adapter can delete it before
    /// posting a newer one.
    ///
    /// `false` when the collection is gone (finished or cancelled meanwhile):
    /// the caller's card belongs to nothing and must be removed.
    pub fn set_prompt_message(&self, lane: i64, message_id: i32) -> bool {
        let _write = session_write_guard();
        match self.load(lane) {
            Some(mut s) => {
                s.prompt_message_id = Some(message_id);
                self.save(&s);
                true
            }
            None => false,
        }
    }

    /// A 完成／取消 press on a card posted before the open batch began: an
    /// old card whose delete failed, still showing buttons. Acting on it would
    /// finish or cancel a batch it was never a card of. Cards posted during
    /// this batch (the collecting card, an older collecting card, the
    /// 「已經在收集中」 card) stay pressable. No open batch is not stale (the
    /// press is a harmless no-op as before).
    pub fn card_is_stale(&self, lane: i64, card_posted: DateTime<Utc>) -> bool {
        match self.load(lane) {
            // Telegram message times are whole seconds, so compare against the
            // batch start truncated to the second too; otherwise a card posted
            // in the same second looks older than the batch.
            Some(s) => card_posted < s.started_at.trunc_subsecs(0),
            None => false,
        }
    }

    pub fn get(&self, lane: i64) -> Option<Session> {
        self.load(lane)
    }

    pub fn open_sessions(&self) -> Vec<Session> {
        let Ok(read) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<Session> = read
            .flatten()
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
            .filter_map(|e| std::fs::read(e.path()).ok())
            .filter_map(|b| serde_json::from_slice::<Session>(&b).ok())
            .collect();
        out.sort_by_key(|s| s.started_at);
        out
    }

    pub fn expired(&self, now: DateTime<Utc>) -> Vec<Session> {
        self.open_sessions()
            .into_iter()
            .filter(|s| s.is_expired(now) && !s.messages.is_empty())
            .collect()
    }

    fn load(&self, lane: i64) -> Option<Session> {
        self.load_key(&lane.to_string())
    }

    fn load_key(&self, key: &str) -> Option<Session> {
        let bytes = std::fs::read(self.path_key(key)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn save(&self, s: &Session) {
        if std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        // Keyed off the session itself so an implicit session can never land
        // in (and clobber) the explicit file for the same lane.
        let path = self.path_key(&s.store_key());
        let tmp = path.with_extension("tmp");
        // Write-then-rename: a kill halfway through must not leave truncated
        // JSON, which would read back as "no session" and silently drop
        // everything typed so far.
        if serde_json::to_vec_pretty(s)
            .ok()
            .and_then(|b| std::fs::write(&tmp, b).ok())
            .is_some()
        {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// What the status card becomes once a collection times out.
///
/// The card still carries 完成 / 取消 buttons at that moment; leaving them
/// there would offer actions that no longer do anything. Replacing the text is
/// how the user learns the batch left without being asked.
pub fn timeout_text(count: usize) -> String {
    format!(
        "⏱ 超過 {} 分鐘沒有新訊息，已自動送出這 {count} 則。",
        IDLE_TIMEOUT.num_minutes()
    )
}

/// Render a finished collection as one prompt.
///
/// Numbered and timestamped because the agent has to be able to tell the parts
/// apart — whether message 3 corrects message 1 or adds to it is not
/// recoverable from concatenated text.
///
/// Times are Taipei. Emitting UTC here is a bug kage has shipped more than
/// once, and it is worse in this block than most: the agent reads these
/// timestamps as "when did he say it".
pub fn merge_for_dispatch(s: &Session) -> String {
    let tz = crate::cron::taipei_offset();
    let mut out = format!("【這是 {} 則訊息合併的一次提問】\n", s.messages.len());
    for (i, m) in s.messages.iter().enumerate() {
        let t = m.received_at.with_timezone(&tz).format("%H:%M");
        out.push_str(&format!("\n[{}] {t}", i + 1));
        if !m.text.trim().is_empty() {
            out.push_str(&format!("  {}", m.text.trim()));
        }
        for _ in &m.attachment_file_ids {
            out.push_str("\n      (附件)");
        }
    }
    out
}

/// Every attachment across the collection, in arrival order.
pub fn merged_attachments(s: &Session) -> Vec<String> {
    s.messages
        .iter()
        .flat_map(|m| m.attachment_file_ids.iter().cloned())
        .collect()
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MultiMsgCallback {
    /// 完成 — hand the collection to the agent.
    Done,
    /// 取消 — discard it.
    Cancel,
    /// 確定重來 — discard and start fresh, after the confirm prompt.
    Restart,
    Upgrade,
}

impl MultiMsgCallback {
    pub fn to_data(&self) -> String {
        match self {
            MultiMsgCallback::Done => "mm_done".into(),
            MultiMsgCallback::Cancel => "mm_cancel".into(),
            MultiMsgCallback::Restart => "mm_restart".into(),
            MultiMsgCallback::Upgrade => "mm_upgrade".into(),
        }
    }

    pub fn from_data(data: &str) -> Option<Self> {
        match data {
            "mm_done" => Some(MultiMsgCallback::Done),
            "mm_cancel" => Some(MultiMsgCallback::Cancel),
            "mm_restart" => Some(MultiMsgCallback::Restart),
            "mm_upgrade" => Some(MultiMsgCallback::Upgrade),
            _ => None,
        }
    }
}

/// Recognise `/multimsg` and `/multimsg done`.
///
/// Returns `None` for anything else, including `/multimsgfoo` — a command that
/// merely starts with the name is not this command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MultiMsgCommand {
    Start,
    Done,
}

pub fn parse_command(text: &str) -> Option<MultiMsgCommand> {
    // Strip a bot suffix so `/multimsg@kage_bot` works in a group.
    let first_line = text.trim().lines().next()?.trim();
    let mut parts = first_line.split_whitespace();
    let head = parts.next()?;
    let head = head.split('@').next()?;
    if head != crate::bot::commands::CommandId::Multimsg.keyword() {
        return None;
    }
    match parts.next() {
        None => Some(MultiMsgCommand::Start),
        Some("done") => Some(MultiMsgCommand::Done),
        Some(_) => None,
    }
}

/// The one status line shown while collecting. Rendered here so every front end
/// says the same thing, and so the wording is testable.
pub fn status_text(count: usize, at_cap: bool) -> String {
    if at_cap {
        return format!(
            "📥 已收集 {count} 則（達上限 {MAX_MESSAGES}）\n\n             再傳的訊息不會被收進來。按「完成」送出，或「取消」丟掉。"
        );
    }
    format!(
        "📥 收集中 · 已有 {count} 則\n\n         繼續傳訊息或檔案都不會觸發 agent。\n         按「完成」一次送出，「取消」全部丟掉。\n         閒置 {} 分鐘會自動送出。",
        IDLE_TIMEOUT.num_minutes()
    )
}

/// The one extra line on the start ack when the 窗內升級 carried a waiting
/// batch along. Said out loud so the user knows the words typed seconds ago
/// are IN the collection — not lost, and not about to dispatch on their own.
pub fn upgrade_note_text(carried: usize) -> String {
    format!("已把等待中的 {carried} 則帶進收集。")
}

pub const IMPLICIT_CARD_BUTTON: &str = "📥 還沒說完";

/// Toast when the press lands after the batch already closed. Deliberately
/// NOT opening a collection: an empty one would swallow the next message
/// with nothing on screen to say why.
pub const UPGRADE_TOO_LATE: &str = "這批已經送出了。要補充直接再傳，或用 /multimsg。";

pub const UPGRADE_NOT_OWNER: &str = "只有發這批訊息的本人能按。";

/// Toast when the lane's explicit collection belongs to someone else —
/// merging would send this user's words under that person's authorisation
/// (「不同人的訊息不要混在一起」).
pub const UPGRADE_LANE_BUSY: &str = "這個主題有人正在用 /multimsg 收集，等他完成後再試。";

/// Text of the card posted the moment an implicit batch opens. It is the
/// same message that later becomes the progress line (「🔎 收到，路由中…」→
/// 「🤔 思考中…」), so it must not claim the model is already thinking —
/// nothing runs until the window closes.
pub fn implicit_card_text(debounce_seconds: u64) -> String {
    format!("📨 收到，{debounce_seconds} 秒內沒補充就送出。")
}

/// What the card says once 還沒說完 turned the batch into a collection: the
/// note that the waiting messages came along, then the ordinary collecting
/// status with the 完成／取消 buttons re-attached by the adapter.
pub fn upgraded_card_text(carried: usize, count: usize, at_cap: bool) -> String {
    format!("{}\n{}", upgrade_note_text(carried), status_text(count, at_cap))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-08-19T02:41:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn msg(id: i32, text: &str, at: DateTime<Utc>) -> CollectedMessage {
        CollectedMessage {
            message_id: id,
            text: text.into(),
            attachment_file_ids: Vec::new(),
            received_at: at,
            edited_at: 0,
        }
    }

    fn store() -> (tempfile::TempDir, MultiMsgStore) {
        let d = tempfile::TempDir::new().unwrap();
        let s = MultiMsgStore::new(d.path());
        (d, s)
    }



    /// Call-site guards. The state machine being right is worth nothing if the
    /// adapter never asks it — the failure would be silent: messages dispatch
    /// one by one exactly as before, and `/multimsg` appears to do nothing.

    /// 呼叫端守衛：`/deploy` 的 preflight 必須真的去問收集狀態。
    /// 只在 `PreflightReport` 上加欄位、卻永遠填空陣列，測試會全綠而功能是死的。
    #[test]
    fn the_deploy_preflight_actually_queries_open_sessions() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            body.contains("services\n        .multimsg\n        .open_sessions()")
                || body.contains("services.multimsg.open_sessions()"),
            "preflight 要實際查有沒有人在收集，不能永遠回空的"
        );
    }

    #[test]
    fn collected_messages_follow_the_anchor_to_done() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            body.contains("chain(extra_absorbed.iter().cloned())"),
            "收集到的訊息要併進 ProgressTracker，才會從 📥 走到 🤔 再到 👍"
        );
        assert!(
            body.contains("collected_refs"),
            "finish 必須把收集到的 message_id 傳下去"
        );
    }

    #[test]
    fn the_dispatch_uses_the_collectors_identity_not_the_button_carrier() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];

        assert!(
            body.contains("let anchor = session
        .messages
        .last()
        .map(|m| (session.user_id, m.message_id));")
                || body.contains(".map(|m| (session.user_id, m.message_id))"),
            "送出時要用收集者本人的 user_id 和他自己的訊息當錨點"
        );
        assert!(
            body.contains("sender_override
            .map(|(uid, _)| uid)"),
            "InboundMessage 的 user_id 必須讓 override 優先，否則仍是 bot"
        );
    }

    /// 卡片是按鈕所在的訊息。在送出前刪掉它，那一輪的表情和回覆全部指向不存在
    /// 的訊息 —— 實際 log：`Bad Request: message to be replied not found`。
    #[test]
    fn the_status_card_is_removed_only_after_the_dispatch() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let finish = body.find("async fn finish_multimsg").expect("finish 應存在");
        let tail = &body[finish..];
        let dispatch = tail.find("dispatch_inbound_unit(").expect("要有 dispatch");
        let delete = tail
            .find("// Card removed only now")
            .expect("送出後要刪卡片");
        assert!(delete > dispatch, "刪卡片必須排在送出之後");
    }
    #[test]
    fn the_adapter_intercepts_before_dispatching() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];

        let intercept = body
            .find("services.multimsg.collect(")
            .expect("收訊息的路徑必須先問收集器");
        let dispatch = body
            .find(&["handle_", "inbound(\n        inbound"].concat())
            .expect("dispatch 進入點應該還在");
        assert!(
            intercept < dispatch,
            "攔截要排在 dispatch 之前，否則訊息照樣觸發 agent"
        );
    }

    #[test]
    fn the_command_is_handled_before_interception() {
        // 否則 `/multimsg done` 會被收進它自己要結束的那一批。
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let cmd = body
            .find("multimsg::parse_command(&text)")
            .expect("指令要被辨識");
        let intercept = body.find("services.multimsg.collect(").unwrap();
        assert!(cmd < intercept, "指令必須先處理，不能被自己收進去");
    }

    #[test]
    fn held_messages_get_a_visible_receipt() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        // 兩個分支各一次：一般收下、以及到達上限。少任何一邊，那條路徑上的
        // 訊息就沒有回執——看起來就像 kage 掛了。第一版只斷言「存在」，突變
        // 只拿掉其中一個仍然是綠的。
        assert_eq!(
            body.matches(r#"react_emoji(&bot, msg.chat.id.0, msg.id.0, "✍")"#).count(),
            2,
            "Held 和 HeldAtCap 兩條路都要貼回執"
        );
    }

    #[test]
    fn every_reaction_emoji_is_one_telegram_accepts() {
        use crate::bot::teloxide_runner::TG_REACTION_EMOJI;
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];

        let mut seen = 0usize;
        for (i, _) in body.match_indices("react_emoji(") {
            // 跳過函式定義本身：它的參數叫 `emoji`，而它 body 裡的 JSON 有
            // `"emoji": emoji`，會被下面的字面值剖析當成一個表情。
            if body[..i].trim_end().ends_with("fn") {
                continue;
            }
            let tail = &body[i..];
            let Some(close) = tail.find(").await") else {
                continue;
            };
            let args = &tail[..close];
            // 最後一個字串字面值就是表情；動態傳入的（沒有引號）跳過。
            let Some(open_q) = args.rfind('"') else { continue };
            let head = &args[..open_q];
            let Some(start_q) = head.rfind('"') else { continue };
            let emoji = &args[start_q + 1..open_q];
            if emoji.is_empty() {
                continue;
            }
            seen += 1;
            assert!(
                TG_REACTION_EMOJI.contains(&emoji),
                "{emoji:?} 不在 Telegram 允許的表情清單裡，setMessageReaction 會回 400，\
                 使用者看不到任何回應"
            );
        }
        assert_eq!(
            seen, 6,
            "應該剛好掃到六個表情字面值，實際 {seen} —— 剖析壞了或呼叫點沒接"
        );
    }

    /// 呼叫端守衛：逾時要有人推。
    ///
    /// `expired()` 寫得再對，沒有計時器去問它就永遠不會有人送——而這正是逾時
    /// 的定義：不會有下一則訊息來觸發檢查。少了這個 spawn，整個功能是死的，
    /// 而所有狀態測試都還是綠的。
    #[test]
    fn a_timer_actually_sweeps_expired_collections() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let run = body.find("pub async fn run_teloxide").expect("啟動函式應存在");
        let tail = &body[run..];
        assert!(
            tail.contains("multimsg.expired("),
            "run_teloxide 必須真的起一個掃描器去問誰逾時了"
        );
        assert!(
            tail.contains("finish_multimsg_expired("),
            "掃到的必須真的送出去，不能只是查一查"
        );
    }

    /// 卡片上還掛著「完成 / 取消」。逾時送出的那一刻那兩顆按鈕就沒有意義了，
    /// 所以要先把卡片換成「已自動送出」，再去 dispatch。
    ///
    /// 順序顛倒的話，那一輪跑完之前他看到的都還是可以按的按鈕。
    #[test]
    fn the_card_says_it_was_sent_before_the_dispatch_starts() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let f = body
            .find("async fn finish_multimsg_expired")
            .expect("逾時送出函式應存在");
        let tail = &body[f..];
        let card = tail
            .find("multimsg::timeout_text(")
            .expect("要把卡片換成逾時文案");
        let dispatch = tail
            .find("pipeline::handle_inbound(")
            .expect("要真的送出去");
        assert!(card < dispatch, "卡片要先改掉，再送出");
    }

    /// 逾時分支必須真的被接。`Collected::Expired` 加了卻沒有 match 臂，編譯器
    /// 不一定會抱怨（有 `_` 的話），而行為會退回成「整批默默消失」。
    #[test]
    fn the_adapter_handles_the_expired_branch() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let arm = body
            .find("Collected::Expired =>")
            .expect("收訊息的地方必須處理逾時，否則那批會消失");
        // 只看這一臂的範圍：從 `Collected::Expired =>` 到下一個 `Collected::`。
        // 否則會掃到隔壁臂，變成別人做的事也算它有做。
        let tail = &body[arm..];
        let this_arm = match tail["Collected::".len()..].find("Collected::") {
            Some(i) => &tail[.."Collected::".len() + i],
            None => tail,
        };
        assert!(
            this_arm.contains("finish_multimsg_expired("),
            "逾時分支要把手上那批送出去，不能只是往下走：{this_arm}"
        );
    }

    #[test]
    fn the_batch_goes_through_the_normal_dispatch_path() {
        // 另開一條 dispatch 路線的話，權限、複審、記錄、附件下載都會各自漂移。
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let finish = body.find("async fn finish_multimsg").expect("finish 應存在");
        let tail = &body[finish..];
        assert!(
            tail.contains("dispatch_inbound_unit("),
            "合併後要走既有的 dispatch，不要另造一條"
        );
    }

    #[test]
    fn the_command_is_registered_in_both_menus() {
        let src = include_str!("../main.rs");
        assert!(
            src.contains("commands::owner_menu()") && src.contains("commands::member_menu()"),
            "main.rs must build both TG menus from the command table"
        );
        let name = crate::bot::commands::CommandId::Multimsg.name();
        assert!(crate::bot::commands::owner_menu().iter().any(|(n, _)| *n == name), "/multimsg must be in both menus");
        assert!(crate::bot::commands::member_menu().iter().any(|(n, _)| *n == name), "/multimsg must be in both menus");
    }
    #[test]
    fn the_command_is_recognised_with_and_without_done() {
        assert_eq!(parse_command("/multimsg"), Some(MultiMsgCommand::Start));
        assert_eq!(parse_command("/multimsg done"), Some(MultiMsgCommand::Done));
        assert_eq!(parse_command("/multimsg@kage_bot"), Some(MultiMsgCommand::Start));
        assert_eq!(parse_command("  /multimsg  "), Some(MultiMsgCommand::Start));
    }

    #[test]
    fn a_command_that_merely_starts_with_the_name_is_not_it() {
        assert_eq!(parse_command("/multimsgfoo"), None);
        assert_eq!(parse_command("/multimsg wat"), None);
        assert_eq!(parse_command("multimsg"), None);
        assert_eq!(parse_command("聊聊 /multimsg"), None);
    }

    #[test]
    fn callback_data_round_trips() {
        for c in [MultiMsgCallback::Done, MultiMsgCallback::Cancel, MultiMsgCallback::Restart] {
            assert_eq!(MultiMsgCallback::from_data(&c.to_data()), Some(c.clone()));
        }
        assert_eq!(MultiMsgCallback::from_data("eff_a:財務"), None);
    }

    #[test]
    fn the_status_line_says_how_to_get_out() {
        let s = status_text(3, false);
        assert!(s.contains('3'));
        assert!(s.contains("完成") && s.contains("取消"), "{s}");
        assert!(s.contains("10"), "逾時分鐘數要講出來: {s}");
    }

    #[test]
    fn at_the_cap_the_status_says_further_messages_are_not_collected() {
        let s = status_text(MAX_MESSAGES, true);
        assert!(
            s.contains("不會被收進來"),
            "到頂了要明說，否則後面傳的東西看起來被吃掉了: {s}"
        );
    }
    #[test]
    fn messages_are_held_instead_of_dispatched() {
        let (_d, st) = store();
        assert_eq!(st.start(3, -1001, None, 111, t0()), Started::Fresh);

        let r = st.collect(3, 111, msg(1, "週末野餐的採買", t0()), t0());
        assert_eq!(r, Collected::Held { count: 1 });
    }

    #[test]
    fn an_album_message_keeps_all_attachments_through_the_collection() {
        let (_d, st) = store();
        assert_eq!(st.start(7, -1001, None, 42, t0()), Started::Fresh);
        let mut m = msg(900, "\u{4e09}\u{5f35}\u{622a}\u{5716}", t0());
        m.attachment_file_ids = vec!["f1".into(), "f2".into(), "f3".into()];
        let r = st.collect(7, 42, m, t0());
        assert_eq!(r, Collected::Held { count: 1 });
        let s = st.finish(7).expect("session should close");
        let files: Vec<String> = s
            .messages
            .iter()
            .flat_map(|mm| mm.attachment_file_ids.clone())
            .collect();
        assert_eq!(files, vec!["f1", "f2", "f3"], "attachments must survive collection");
    }

    #[test]
    fn no_open_session_means_dispatch_normally() {
        let (_d, st) = store();
        assert_eq!(
            st.collect(3, 111, msg(1, "x", t0()), t0()),
            Collected::PassThrough
        );
    }

    /// The permission rule. A batch carries one authorisation; absorbing
    /// someone else's message would answer it with the opener's permissions.
    #[test]
    fn another_persons_message_is_never_collected() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        let r = st.collect(3, 222, msg(2, "小綠隊今天怎麼樣", t0()), t0());
        assert_eq!(r, Collected::PassThrough, "她的訊息必須自己觸發一輪");
        assert_eq!(st.get(3).unwrap().messages.len(), 0, "也不能被吞進他的批次");
    }

    fn ms(n: u64) -> std::time::Duration {
        std::time::Duration::from_millis(n)
    }

    #[test]
    fn one_message_moves_the_card_once_after_the_quiet_period() {
        let mut d = CardBottomDebounce::default();
        d.touch(3, ms(0));
        assert!(!d.take_if_due(3, ms(1499)), "not before the debounce elapses");
        assert!(d.take_if_due(3, ms(1500)), "due once the lane has been quiet");
        assert!(!d.take_if_due(3, ms(1600)), "one burst moves the card once");
    }

    #[test]
    fn a_burst_inside_one_second_moves_the_card_once() {
        let mut d = CardBottomDebounce::default();
        // Five messages 200 ms apart; each schedules a timer for touch+1500.
        let touches = [0u64, 200, 400, 600, 800];
        for t in touches {
            d.touch(3, ms(t));
        }
        let fired = touches
            .iter()
            .filter(|t| d.take_if_due(3, ms(**t + 1500)))
            .count();
        assert_eq!(fired, 1, "only the timer after the last message moves the card");
    }

    #[test]
    fn a_later_message_postpones_the_move() {
        let mut d = CardBottomDebounce::default();
        d.touch(3, ms(0));
        d.touch(3, ms(1000));
        assert!(!d.take_if_due(3, ms(1500)), "newer message resets the quiet period");
        assert!(d.take_if_due(3, ms(2500)));
    }

    #[test]
    fn lanes_debounce_independently() {
        let mut d = CardBottomDebounce::default();
        d.touch(3, ms(0));
        d.touch(4, ms(1000));
        assert!(d.take_if_due(3, ms(1500)));
        assert!(!d.take_if_due(4, ms(1500)));
        assert!(d.take_if_due(4, ms(2500)));
    }

    #[test]
    fn the_debounce_is_one_and_a_half_seconds() {
        assert_eq!(CARD_BOTTOM_DEBOUNCE, ms(1500));
    }

    /// Strip the test section and `//` comment lines so a needle can only
    /// match real code.
    fn production_code(src: &str) -> String {
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        body.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Call-site guard: both intake paths (single message, album) must send
    /// every held message through the move-to-bottom scheduler, and must not
    /// gate it on a counter.
    #[test]
    fn single_and_album_paths_move_the_card_on_every_message() {
        let code = production_code(include_str!("teloxide_runner.rs"));
        let sched = ["schedule_multimsg", "_card_bottom("].concat();
        let held = ["Collected::Held", " { count } => {"].concat();
        let mut sites = 0;
        for (pos, _) in code.match_indices(&held) {
            let tail = &code[pos..];
            let end = tail[held.len()..]
                .find("Collected::")
                .map(|i| i + held.len())
                .unwrap_or(tail.len());
            let arm = &tail[..end];
            assert!(arm.contains(&sched), "Held arm must schedule the card move: {arm}");
            assert!(
                arm.contains("update_multimsg_card_count("),
                "Held arm must still refresh the count in place: {arm}"
            );
            assert!(!arm.contains("if remind"), "no counter gate: {arm}");
            // The schedule call is the first statement of the arm: nothing
            // conditional before it (any `if`/`match`/`&&` would gate it), and
            // it runs before the awaited receipt/edit so the debounce clock
            // starts at arrival, not after Telegram answers.
            let at = arm.find(&sched).unwrap();
            let before = &arm[..at];
            for gate in ["if ", "match ", "&&", "while ", "for "] {
                assert!(!before.contains(gate), "schedule must be ungated ({gate}): {arm}");
            }
            for slow in ["react_emoji(", "update_multimsg_card_count("] {
                let slow_at = arm.find(slow).expect("arm still does this");
                assert!(at < slow_at, "schedule before awaited {slow}: {arm}");
            }
            if let Some(why) = held_arm_gate(arm) {
                panic!("{why}: {arm}");
            }
            sites += 1;
        }
        assert_eq!(sites, 2, "single-message and album call sites");
    }

    /// Anything that could make the in-place count update conditional: the
    /// text from the schedule call up to the update call (and the update
    /// call's own statement) must hold no branch, comparison or early exit.
    fn held_arm_gate(arm: &str) -> Option<String> {
        let sched = ["schedule_multimsg", "_card_bottom("].concat();
        let upd = ["update_multimsg", "_card_count("].concat();
        let from = arm.find(&sched)?;
        let to = arm.find(&upd)?;
        if to < from {
            return Some("update must come after the schedule".into());
        }
        let between = &arm[from..to];
        for gate in ["if ", "match ", "&&", "||", "while ", "for ", "return", "count >", "count <", "count %", "count =="] {
            if between.contains(gate) {
                return Some(format!("count update is gated by `{gate}`"));
            }
        }
        None
    }

    /// The guard itself must catch the regression it exists for: the update
    /// wrapped in a counter condition (the live path then only refreshed the
    /// number every fifth message).
    #[test]
    fn the_held_arm_guard_catches_a_count_gated_update() {
        let ok = "schedule_multimsg_card_bottom(&bot);\nreact_emoji(&bot).await;\nupdate_multimsg_card_count(&bot, count).await;";
        assert_eq!(held_arm_gate(ok), None);
        for bad in [
            "schedule_multimsg_card_bottom(&bot);\nreact_emoji(&bot).await;\nif count >= 5 {\nupdate_multimsg_card_count(&bot, count).await;\n}",
            "schedule_multimsg_card_bottom(&bot);\nif count % 5 == 0 { update_multimsg_card_count(&bot, count).await; }",
            "schedule_multimsg_card_bottom(&bot);\nmatch count { 5 => update_multimsg_card_count(&bot, count).await, _ => {} }",
            "schedule_multimsg_card_bottom(&bot);\nreturn_early();\nupdate_multimsg_card_count(&bot, count).await;",
        ] {
            assert!(held_arm_gate(bad).is_some(), "must flag: {bad}");
        }
    }

    /// The scheduler must wait on the shared debounce, then re-post.
    #[test]
    fn the_scheduler_uses_the_debounce_then_reposts() {
        let code = production_code(include_str!("teloxide_runner.rs"));
        let f = fn_body(&code, "fn schedule_multimsg_card_bottom(");
        for needle in [
            "multimsg::card_bottom_touch(",
            "CARD_BOTTOM_DEBOUNCE",
            "multimsg::card_bottom_due(",
            "refresh_multimsg_card(",
        ] {
            assert!(f.contains(needle), "scheduler must call {needle}: {f}");
        }
        let due = f.find("card_bottom_due(").unwrap();
        let repost = f.find("refresh_multimsg_card(").unwrap();
        assert!(due < repost, "re-post only after the debounce check");
    }

    /// Real-clock wrappers: a touch is not due at once, is due once after the
    /// debounce, and only once.
    #[test]
    fn the_real_clock_wrappers_wait_the_debounce_then_fire_once() {
        let lane = 9_100_001_i64;
        assert!(!card_bottom_due(lane), "no touch, nothing due");
        card_bottom_touch(lane);
        assert!(!card_bottom_due(lane), "a fresh touch is not due");
        std::thread::sleep(CARD_BOTTOM_DEBOUNCE + ms(200));
        assert!(card_bottom_due(lane), "quiet for the debounce: due");
        assert!(!card_bottom_due(lane), "due fires only once");
    }

    /// The scheduler bails out when the debounce says not-due, and the cap
    /// flag it passes on is `count >= MAX_MESSAGES`.
    #[test]
    fn the_scheduler_returns_when_not_due_and_flags_the_cap_at_the_limit() {
        let code = production_code(include_str!("teloxide_runner.rs"));
        let f = fn_body(&code, "fn schedule_multimsg_card_bottom(");
        let squashed: String = f.chars().filter(|c| !c.is_whitespace()).collect();
        let gate = ["if!crate::bot::multimsg::", "card_bottom_due(lane){return;}"].concat();
        assert!(squashed.contains(&gate), "must return when not due: {f}");
        let cap = ["count>=crate::bot::multimsg::", "MAX_MESSAGES"].concat();
        assert!(squashed.contains(&cap), "cap flag is count >= MAX_MESSAGES: {f}");
    }

    #[test]
    fn recording_a_card_for_a_closed_collection_reports_it() {
        let (_d, st) = store();
        assert!(!st.set_prompt_message(3, 500), "no session: the card is an orphan");
        st.start(3, -1001, None, 111, t0());
        assert!(st.set_prompt_message(3, 500));
        assert_eq!(st.get(3).unwrap().prompt_message_id, Some(500));
        st.finish(3);
        assert!(!st.set_prompt_message(3, 501), "closed meanwhile");
    }

    /// Collecting and recording a card id from two tasks must not lose a
    /// collected message.
    #[test]
    fn a_card_id_write_never_drops_a_collected_message() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        let writer = st.clone();
        let h = std::thread::spawn(move || {
            for i in 0..200 {
                writer.set_prompt_message(3, 1000 + i);
            }
        });
        for i in 1..=MAX_MESSAGES as i32 {
            st.collect(3, 111, msg(i, "x", t0()), t0());
        }
        h.join().unwrap();
        assert_eq!(st.get(3).unwrap().messages.len(), MAX_MESSAGES);
    }

    /// Cancel and finish take the same guard as the writers: a background
    /// card write can no longer put a cancelled collection back.
    #[test]
    fn cancel_and_finish_share_the_session_write_guard() {
        let code = production_code(include_str!("multimsg.rs"));
        for f in ["pub fn cancel(", "pub fn finish(", "pub fn finish_key("] {
            let body = fn_body_any(&code, f);
            assert!(body.contains("session_write_guard()"), "{f} must hold the guard: {body}");
        }
    }

    /// Cancel racing a background card write never leaves the collection
    /// alive: once cancel returned, the session stays gone.
    #[test]
    fn a_cancel_is_not_undone_by_a_late_card_write() {
        for _ in 0..50 {
            let (_d, st) = store();
            st.start(3, -1001, None, 111, t0());
            let writer = st.clone();
            let h = std::thread::spawn(move || {
                for i in 0..200 {
                    writer.set_prompt_message(3, 1000 + i);
                }
            });
            st.cancel(3);
            h.join().unwrap();
            assert!(st.get(3).is_none(), "cancelled collection came back");
        }
    }

    /// A card posted for an older batch is refused by a newer one on the same
    /// lane.
    #[test]
    fn a_card_for_an_older_batch_is_refused_by_the_newer_batch() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        let old = st.batch_id(3);
        st.finish(3);
        st.start(3, -1001, None, 111, t0() + Duration::seconds(30));
        assert!(!st.set_prompt_message_for_batch(3, old, 700), "old batch's card");
        assert_eq!(st.get(3).unwrap().prompt_message_id, None, "new batch untouched");
        let cur = st.batch_id(3);
        assert!(st.set_prompt_message_for_batch(3, cur, 701));
        assert_eq!(st.get(3).unwrap().prompt_message_id, Some(701));
        st.finish(3);
        assert!(!st.set_prompt_message_for_batch(3, cur, 702), "closed batch");
    }

    /// Call sites: the re-post writes its card id by batch identity, and a
    /// timer from another batch does not move the card.
    #[test]
    fn the_card_move_is_tied_to_its_batch_at_the_call_sites() {
        let code = production_code(include_str!("teloxide_runner.rs"));
        let refresh = fn_body(&code, "async fn refresh_multimsg_card(");
        let id_at = refresh.find("batch_id(").expect("captures the batch before posting");
        let send_at = refresh.find(".send(").unwrap();
        assert!(id_at < send_at, "capture before the send: {refresh}");
        let w = ["set_prompt_message", "_for_batch("].concat();
        assert!(refresh.contains(&w), "id written by batch identity: {refresh}");
        let sched = fn_body(&code, "fn schedule_multimsg_card_bottom(");
        let cap = sched.find("batch_id(").expect("captures the batch at schedule time");
        let spawn = sched.find("tokio::spawn").unwrap();
        assert!(cap < spawn, "capture before the timer starts: {sched}");
        let lock = sched.find("CARD_MOVE_LOCK").unwrap();
        let cmp = sched[lock..].find("batch_id(").expect("compares the batch after the wait") + lock;
        let due = sched.find("card_bottom_due(").unwrap();
        assert!(cmp < due, "batch check before the debounce is consumed: {sched}");
    }

    /// Old card whose delete failed: its buttons must not reach the new batch.
    #[test]
    fn an_old_card_is_stale_for_the_next_batch() {
        let (_d, st) = store();
        assert!(!st.card_is_stale(4, t0()), "no batch, nothing is stale");
        st.start(4, -1001, None, 111, t0());
        let first_card = t0() + Duration::seconds(5);
        assert!(!st.card_is_stale(4, first_card), "this batch's card is live");
        st.finish(4);
        st.start(4, -1001, None, 111, t0() + Duration::seconds(30));
        assert!(st.card_is_stale(4, first_card), "card from the first batch");
        let second_card = t0() + Duration::seconds(35);
        assert!(!st.card_is_stale(4, second_card), "card from this batch");
    }

    /// Telegram dates are whole seconds; the batch start has sub-seconds.
    #[test]
    fn a_prompt_posted_during_the_batch_is_not_stale() {
        let (_d, st) = store();
        st.start(4, -1001, None, 111, t0() + Duration::seconds(30) + Duration::milliseconds(700));
        assert!(
            !st.card_is_stale(4, t0() + Duration::seconds(30)),
            "same whole second as the batch start"
        );
        assert!(
            st.card_is_stale(4, t0() + Duration::seconds(29)),
            "a second earlier is from before the batch"
        );
    }

    /// Call site: the cap-hit reposts race the background timer's repost, so
    /// both must hold the same move lock (not inside refresh: the timer holds
    /// it already).
    #[test]
    fn cap_reposts_take_the_card_move_lock() {
        let code = production_code(include_str!("teloxide_runner.rs"));
        let mut found = 0;
        for (at, _) in code.match_indices("HeldAtCap { count } =>") {
            let rest = &code[at..];
            let end = rest.find("return Ok(());").expect("arm ends in return");
            let arm = &rest[..end];
            let lock = arm.find("CARD_MOVE_LOCK.lock()").expect("arm takes the lock");
            let refresh = arm.find("refresh_multimsg_card(").expect("arm reposts");
            assert!(lock < refresh, "lock before the repost: {arm}");
            found += 1;
        }
        assert_eq!(found, 2, "single-message and album arms");
    }

    /// Call site: 完成／取消 are refused on a stale card before anything acts.
    #[test]
    fn the_press_handler_refuses_a_stale_card_before_acting() {
        let code = production_code(include_str!("teloxide_runner.rs"));
        let f = fn_body(&code, "async fn handle_multimsg_click(");
        let stale = f.find("card_is_stale(").expect("click handler must check the card");
        let arms = f.find("match action").unwrap();
        assert!(stale < arms, "check before any arm acts: {f}");
        assert!(
            f[stale..arms].contains("card_is_stale(lane, msg.date)"),
            "judged by the card's posted time: {f}"
        );
        let guard = &f[f.find("matches!(action").expect("guard on the action")..arms];
        assert!(guard.contains("return;"), "stale press must return: {f}");
        assert!(guard.contains("MultiMsgCallback::Cancel"), "Cancel covered: {f}");
        assert!(guard.contains("MultiMsgCallback::Done"), "Done covered: {f}");
    }

    /// Call site: the old card goes only after the new one is sent and recorded,
    /// so a failed send leaves the user a card with buttons.
    #[test]
    fn the_old_card_is_deleted_only_after_the_new_one_is_recorded() {
        let code = production_code(include_str!("teloxide_runner.rs"));
        let f = fn_body(&code, "async fn refresh_multimsg_card(");
        let send = f.find("send.await").expect("send");
        let record = f.find("set_prompt_message_for_batch(").expect("record");
        let del = f.find("MessageId(prev)").expect("delete previous card");
        assert!(send < record && record < del, "send, record, then delete old: {f}");
        assert_eq!(f.matches("MessageId(prev)").count(), 1, "one delete of the old card: {f}");
    }

    /// The upgrade merge (implicit batch into the explicit one) is one
    /// load-modify-save too; a card write must not interleave with it.
    #[test]
    fn the_upgrade_merge_holds_the_session_write_guard() {
        let code = production_code(include_str!("multimsg.rs"));
        let body = fn_body_any(&code, "pub fn upgrade_implicit_to_explicit(");
        assert!(body.contains("session_write_guard()"), "{body}");
        assert!(!body.contains("self.finish_implicit("), "the guard is not re-entrant: {body}");
    }

    /// Both read-modify-write paths take the shared write guard.
    #[test]
    fn collect_and_card_id_write_share_the_session_write_guard() {
        let code = production_code(include_str!("multimsg.rs"));
        for f in ["pub fn collect(", "pub fn set_prompt_message("] {
            let body = fn_body_any(&code, f);
            assert!(body.contains("session_write_guard()"), "{f} must hold the guard: {body}");
        }
    }

    /// Text of the item starting at `needle` up to the next `\n    pub fn `/`\n    fn `.
    fn fn_body_any<'a>(code: &'a str, needle: &str) -> &'a str {
        let start = code.find(needle).unwrap_or_else(|| panic!("{needle} should exist"));
        let tail = &code[start + needle.len()..];
        let end = [tail.find("\n    pub fn "), tail.find("\n    fn ")]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(tail.len());
        &tail[..end]
    }

    /// The re-post must wait for the debounce *before* asking whether it is
    /// due, run one move at a time, drop a card that outlived its collection,
    /// and bring the number up to date when messages arrived meanwhile.
    #[test]
    fn the_repost_is_serialised_and_cleans_up_after_a_race() {
        let code = production_code(include_str!("teloxide_runner.rs"));
        let sched = fn_body(&code, "fn schedule_multimsg_card_bottom(");
        let due = sched.find("card_bottom_due(").unwrap();
        let sleep_at = sched.find("sleep(").expect("waits the debounce");
        assert!(sleep_at < due, "sleep before the due check: {sched}");
        let lock = sched.find("CARD_MOVE_LOCK").expect("one move at a time");
        assert!(lock < due, "take the move lock before the due check: {sched}");
        let refresh = fn_body(&code, "async fn refresh_multimsg_card(");
        let set = refresh.find("set_prompt_message_for_batch(").expect("records the card");
        assert!(refresh[set..].contains(".delete("), "deletes an orphaned card: {refresh}");
        assert!(
            refresh[set..].contains("update_multimsg_card_count("),
            "refreshes a stale number: {refresh}"
        );
    }

    /// The re-posted card must not ping.
    #[test]
    fn the_reposted_card_is_silent() {
        let code = production_code(include_str!("teloxide_runner.rs"));
        let f = fn_body(&code, "async fn refresh_multimsg_card(");
        let silent = [".disable_", "notification(true)"].concat();
        assert!(f.contains(&silent), "re-post must be silent: {f}");
        let send = f.find(".send(").expect("posts a card");
        assert!(f.find(&silent).unwrap() > send);
    }

    #[test]
    fn collection_stops_at_the_cap() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        for i in 1..=MAX_MESSAGES as i32 {
            st.collect(3, 111, msg(i, "x", t0()), t0());
        }
        let r = st.collect(3, 111, msg(99, "one too many", t0()), t0());
        assert_eq!(r, Collected::HeldAtCap { count: MAX_MESSAGES });
        assert_eq!(st.get(3).unwrap().messages.len(), MAX_MESSAGES);
    }

    #[test]
    fn an_idle_collection_expires_and_stops_swallowing() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        st.collect(3, 111, msg(1, "早上打到一半", t0()), t0());

        let later = t0() + Duration::minutes(11);
        assert_eq!(
            st.collect(3, 111, msg(2, "新的問題", later), later),
            Collected::Expired,
            "逾時之後的訊息要正常回答，不能被吞進一小時前的批次"
        );
        assert!(
            st.get(3).is_some_and(|s| s.messages.len() == 1),
            "逾時的那批要留著給呼叫端送出，不能在這裡就消失"
        );
    }

    /// 逾時要由計時器推，不能等下一則訊息——因為「沒有下一則」正是逾時的定義。
    /// 沒有這個查詢，掃描器就無從得知該送誰。
    #[test]
    fn expired_lists_idle_collections_that_still_hold_something() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        st.collect(3, 111, msg(1, "有東西的", t0()), t0());
        st.start(4, -1001, None, 111, t0()); // 開著但空的
        st.start(5, -1001, None, 111, t0());
        let fresh = t0() + Duration::minutes(9);
        st.collect(5, 111, msg(2, "還在打字", fresh), fresh);

        let due = st.expired(t0() + Duration::minutes(11));
        let lanes: Vec<i64> = due.iter().map(|s| s.lane).collect();

        assert_eq!(lanes, vec![3], "只有『逾時且有內容』的那條要送");
        assert_eq!(due[0].chat_id, -1001, "掃描器沒有 inbound 可讀，chat 要從 session 拿");
    }

    #[test]
    fn a_still_active_collection_is_never_swept() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        let mut now = t0();
        for i in 1..=3 {
            now += Duration::minutes(9);
            st.collect(3, 111, msg(i, "x", now), now);
            assert!(
                st.expired(now).is_empty(),
                "每則訊息都重算閒置時間，第 {i} 則之後不該被掃到"
            );
        }
    }

    #[test]
    fn the_card_count_updates_on_every_held_message() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let arm = body
            .find("Collected::Held { count } => {")
            .expect("Held 分支應存在");
        let tail = &body[arm..];
        let end = tail["Collected::".len()..]
            .find("Collected::")
            .map(|i| i + "Collected::".len())
            .unwrap_or(tail.len());
        let this_arm = &tail[..end];

        assert!(
            this_arm.contains("update_multimsg_card_count("),
            "每一則被收下的訊息都要更新卡片上的數字，不能只有每五則那次：{this_arm}"
        );
    }

    /// 逾時文案：v0.0.61 起行為從「取消」改成「送出」，但這一句沒跟著改，
    /// 於是畫面持續告訴使用者「你打的東西會被丟掉」——**行為改了，文案沒改，
    /// 而使用者信的是文案。**
    #[test]
    fn the_collecting_card_does_not_threaten_to_discard() {
        let t = status_text(3, false);
        assert!(t.contains("自動送出"), "逾時是送出，不是取消：{t}");
        assert!(
            !t.contains("自動取消"),
            "行為已經改成逾時送出，文案不能還寫取消：{t}"
        );
    }

    #[test]
    fn the_timeout_card_says_it_was_sent_not_cancelled() {
        let t = timeout_text(4);
        assert!(t.contains('4'), "要講清楚送出了幾則");
        assert!(t.contains("10"), "要講清楚是多久沒動靜");
        assert!(t.contains("已自動送出"), "他要看到的是『送出』");
        assert!(
            !t.contains("取消") && !t.contains("丟掉"),
            "逾時不再是取消，卡片不能還寫著取消：{t}"
        );
    }

    #[test]
    fn each_message_resets_the_idle_clock() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        let mut now = t0();
        for i in 1..=5 {
            now += Duration::minutes(9); // 每次都在逾時前
            assert!(
                matches!(st.collect(3, 111, msg(i, "x", now), now), Collected::Held { .. }),
                "第 {i} 則不該被判逾時"
            );
        }
    }

    #[test]
    fn reissuing_the_command_does_not_silently_discard() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        for i in 1..=10 {
            st.collect(3, 111, msg(i, "x", t0()), t0());
        }
        assert_eq!(st.start(3, -1001, None, 111, t0()), Started::AlreadyOpen { count: 10 });
        assert_eq!(
            st.get(3).unwrap().messages.len(),
            10,
            "手滑再下一次指令不該把打了十則的東西清掉"
        );
    }

    #[test]
    fn an_explicit_restart_does_discard() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        st.collect(3, 111, msg(1, "x", t0()), t0());
        st.restart(3, -1001, None, 111, t0());
        assert_eq!(st.get(3).unwrap().messages.len(), 0);
    }

    #[test]
    fn a_collection_survives_a_restart_of_kage() {
        // 同一個資料夾重新建 store = 重開機之後。
        let d = tempfile::TempDir::new().unwrap();
        {
            let st = MultiMsgStore::new(d.path());
            st.start(3, -1001, None, 111, t0());
            st.collect(3, 111, msg(1, "打到一半", t0()), t0());
        }
        let st2 = MultiMsgStore::new(d.path());
        let s = st2.get(3).expect("重啟後收集中的內容必須還在");
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.messages[0].text, "打到一半");
    }

    #[test]
    fn open_sessions_are_visible_for_the_restart_guard() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        st.collect(3, 111, msg(1, "x", t0()), t0());
        st.start(9, -1001, None, 111, t0() + Duration::minutes(1));

        let open = st.open_sessions();
        assert_eq!(open.len(), 2, "/deploy 要看得到有人正在打字");
        assert_eq!(open[0].lane, 3, "最早開始的排前面");
    }

    #[test]
    fn finishing_hands_back_everything_and_closes() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        st.collect(3, 111, msg(1, "a", t0()), t0());
        st.collect(3, 111, msg(2, "b", t0()), t0());

        let s = st.finish(3).unwrap();
        assert_eq!(s.messages.len(), 2);
        assert!(st.get(3).is_none(), "完成之後不該還開著");
    }

    #[test]
    fn the_merged_prompt_numbers_and_timestamps_each_part() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        st.collect(3, 111, msg(1, "週末野餐的採買清單", t0()), t0());
        st.collect(3, 111, msg(2, "幫我算每人分攤多少", t0()), t0());

        let out = merge_for_dispatch(&st.finish(3).unwrap());
        assert!(out.contains("2 則訊息合併"), "{out}");
        assert!(out.contains("[1]") && out.contains("[2]"), "{out}");
        // 02:41 UTC = 10:41 台北。時區記錯是 kage 的慣犯 bug。
        assert!(out.contains("10:41"), "時間要用台北時間: {out}");
        assert!(!out.contains("02:41"), "UTC 洩漏到提示裡: {out}");
    }

    #[test]
    fn attachments_ride_along_with_their_description() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        st.collect(3, 111, msg(1, "這是收據", t0()), t0());
        st.collect(
            3,
            111,
            CollectedMessage {
                message_id: 2,
                text: String::new(),
                attachment_file_ids: vec!["AgACAgUAAxk-收據".to_string()],
                received_at: t0(),
            edited_at: 0,
            },
            t0(),
        );

        let s = st.finish(3).unwrap();
        assert_eq!(merged_attachments(&s), vec!["AgACAgUAAxk-收據".to_string()]);
        assert!(merge_for_dispatch(&s).contains("(附件)"), "提示要標出哪一則帶了檔案");
    }

    #[test]
    fn a_corrupt_file_reads_as_no_session_rather_than_crashing() {
        let (d, st) = store();
        std::fs::create_dir_all(d.path().join("multimsg")).unwrap();
        std::fs::write(d.path().join("multimsg").join("3.json"), b"{ broken").unwrap();
        assert!(st.get(3).is_none());
        assert_eq!(
            st.collect(3, 111, msg(1, "x", t0()), t0()),
            Collected::PassThrough,
            "壞掉的狀態檔不能讓訊息消失——要退回正常回答"
        );
    }


    /// key = lane × user。兩個人在同一個 topic 交錯打字，各自成批——混在一起
    /// 會變成「一批帶兩份授權」，dispatch 邊界就得選一個角色去回另一個人的話。
    #[test]
    fn implicit_batches_are_keyed_per_lane_and_user() {
        let (_d, st) = store();
        assert_eq!(
            st.offer_implicit(3, -1001, None, 111, msg(1, "小橙的第一則", t0()), t0()),
            ImplicitOffer::Held { count: 1 }
        );
        assert_eq!(
            st.offer_implicit(3, -1001, None, 222, msg(2, "小藍的第一則", t0()), t0()),
            ImplicitOffer::Held { count: 1 },
            "同 lane 另一個 user 是另一批，不是第二則"
        );
        assert_eq!(
            st.offer_implicit(3, -1001, None, 111, msg(3, "小橙的第二則", t0()), t0()),
            ImplicitOffer::Held { count: 2 }
        );

        let a = st.get_implicit(3, 111).expect("小橙的批次要在");
        let b = st.get_implicit(3, 222).expect("小藍的批次要在");
        assert_eq!(a.messages.len(), 2);
        assert_eq!(b.messages.len(), 1);
        assert_eq!(a.mode, Mode::Implicit);
        assert!(
            a.messages.iter().all(|m| m.text.contains("小橙")),
            "批次內容不能交叉汙染"
        );
    }

    /// 檔名規則：explicit 維持 `<lane>.json`（舊格式），implicit 是
    /// `<lane>-u<user>.json`。同 lane 同時各開一個也不能互相蓋檔。
    #[test]
    fn implicit_files_do_not_collide_with_explicit_ones() {
        let (d, st) = store();
        st.start(3, -1001, None, 111, t0());
        st.collect(3, 111, msg(1, "explicit 批", t0()), t0());
        st.offer_implicit(3, -1001, None, 111, msg(2, "implicit 批", t0()), t0());

        let dir = d.path().join("multimsg");
        assert!(dir.join("3.json").exists(), "explicit 檔名不能變——舊機制原樣");
        assert!(dir.join("3-u111.json").exists(), "implicit 要落在 lane×user 檔");

        // 而且互不可見：explicit 的 collect 只看 explicit 檔。
        let s = st.get(3).unwrap();
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.messages[0].text, "explicit 批");
        assert_eq!(st.get_implicit(3, 111).unwrap().messages[0].text, "implicit 批");
    }

    /// 向後相容：這個功能上線前寫入的 session 檔沒有 `mode` 欄位。它們全是
    /// `/multimsg` 批次，讀回來必須是 Explicit——讀不回來 = 重啟後正在收集的
    /// 批次無聲消失，正是這個模組存在要防的事。
    #[test]
    fn a_pre_debounce_session_file_reads_as_explicit() {
        let (d, st) = store();
        std::fs::create_dir_all(d.path().join("multimsg")).unwrap();
        std::fs::write(
            d.path().join("multimsg").join("7.json"),
            r#"{
  "lane": 7,
  "chat_id": -1001,
  "thread_id": null,
  "user_id": 111,
  "started_at": "2026-08-19T02:41:00Z",
  "last_activity": "2026-08-19T02:41:00Z",
  "prompt_message_id": 42,
  "messages": [
    {
      "message_id": 1,
      "text": "舊版打到一半的",
      "attachment_file_ids": [],
      "received_at": "2026-08-19T02:41:00Z"
    }
  ]
}"#,
        )
        .unwrap();
        let s = st.get(7).expect("舊檔必須讀得回來");
        assert_eq!(s.mode, Mode::Explicit, "沒有 mode 欄位的舊檔都是 /multimsg 批");
        assert_eq!(s.messages.len(), 1);
    }

    /// 到頂 30 的行為表（§1）：implicit 不是 hold 等按鈕，是立刻送。第 30 則
    /// 回 CapReached（訊息有收進去），呼叫端關批送出；第 31 則自然開新批。
    /// 連發者永不 idle，這個上限是連發洞唯一的塞子——歸因別再寫錯。
    #[test]
    fn the_thirtieth_message_reports_cap_reached_and_the_next_starts_fresh() {
        let (_d, st) = store();
        for i in 1..30 {
            assert_eq!(
                st.offer_implicit(3, -1001, None, 111, msg(i, "x", t0()), t0()),
                ImplicitOffer::Held { count: i as usize },
                "第 {i} 則還沒到頂"
            );
        }
        assert_eq!(
            st.offer_implicit(3, -1001, None, 111, msg(30, "第三十則", t0()), t0()),
            ImplicitOffer::CapReached { count: MAX_MESSAGES },
            "第 30 則要收下並要求立刻送出"
        );
        let s = st.finish_implicit(3, 111).expect("到頂的批次要送得出去");
        assert_eq!(s.messages.len(), MAX_MESSAGES);

        assert_eq!(
            st.offer_implicit(3, -1001, None, 111, msg(31, "第三十一則", t0()), t0()),
            ImplicitOffer::Held { count: 1 },
            "第 31 則開新批"
        );
    }

    #[test]
    fn a_finished_implicit_batch_leaves_nothing_behind() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "a", t0()), t0());
        assert!(st.finish_implicit(3, 111).is_some());
        assert!(st.get_implicit(3, 111).is_none(), "finish 之後不該還開著");
        assert!(
            st.finish_implicit(3, 111).is_none(),
            "double-fire 的第二發要拿到 None，不能重複 dispatch"
        );
    }

    /// 視窗內刪除 → 踢出批次（修「孤兒回覆快刪型」：送出後 agent 回覆一則
    /// 已不存在的訊息）。close 時逐則 probe，probe 失敗的用這個踢。
    #[test]
    fn a_deleted_message_is_kicked_from_the_batch() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "留下", t0()), t0());
        st.offer_implicit(3, -1001, None, 111, msg(2, "手滑要刪", t0()), t0());
        let mut s = st.finish_implicit(3, 111).unwrap();

        assert!(s.remove_message(2), "在批次裡的要踢得掉");
        assert!(!s.remove_message(99), "不在批次裡的不能謊報有踢");
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.messages[0].text, "留下");
    }

    /// 視窗內編輯 → 替換內容 + 重置安靜時鐘。編輯代表他還在想，倒數要重來。
    #[test]
    fn an_edit_replaces_the_text_and_resets_the_quiet_clock() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "打錯的版本", t0()), t0());

        let later = t0() + Duration::seconds(3);
        assert_eq!(st.replace_message_text_implicit(3, 111, 1, "改好的版本", 5, later), ReplaceOutcome::Replaced);

        let s = st.get_implicit(3, 111).unwrap();
        assert_eq!(s.messages[0].text, "改好的版本");
        assert_eq!(s.last_activity, later, "編輯要把 last_activity 推走");
        assert!(
            !s.is_quiet(later + Duration::seconds(4), 5),
            "編輯後 4 秒還不算安靜——倒數從編輯那一刻重來"
        );
    }

    /// Review ①：版本（Telegram 的 edit_date）跟文字一起存在收集清單裡。
    /// 舊的編輯晚到 → Stale、文字不動；相等照套；原訊息（0）任何編輯都套。
    #[test]
    fn an_older_edit_arriving_after_a_newer_one_is_stale() {
        let (d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "原文", t0()), t0());
        let at = |n| t0() + Duration::seconds(n);
        assert_eq!(st.replace_message_text_implicit(3, 111, 1, "新的", 20, at(1)), ReplaceOutcome::Replaced);
        assert_eq!(st.replace_message_text_implicit(3, 111, 1, "舊的", 10, at(2)), ReplaceOutcome::Stale);
        let s = st.get_implicit(3, 111).unwrap();
        assert_eq!(s.messages[0].text, "新的", "舊的編輯不能蓋掉新的");
        assert_eq!(s.last_activity, at(1), "被拒絕的編輯不推倒數");
        // 跨行程：檔案存下來、另一個 store 讀回來，版本還在。
        let reopened = MultiMsgStore::new(d.path());
        assert_eq!(reopened.replace_message_text_implicit(3, 111, 1, "更舊的", 15, at(3)), ReplaceOutcome::Stale);
        assert_eq!(reopened.get_implicit(3, 111).unwrap().messages[0].text, "新的");
        // 相等照套（同一秒內兩次編輯逆序是已知限制）。
        assert_eq!(reopened.replace_message_text_implicit(3, 111, 1, "同秒", 20, at(4)), ReplaceOutcome::Replaced);
        assert_eq!(reopened.get_implicit(3, 111).unwrap().messages[0].text, "同秒");
        // 更新的照套。
        assert_eq!(reopened.replace_message_text_implicit(3, 111, 1, "最新", 30, at(5)), ReplaceOutcome::Replaced);
    }

    /// 沒有 `edited_at` 的舊檔當原訊息（0）讀；原訊息接受任何編輯。
    #[test]
    fn a_session_file_without_edited_at_reads_as_an_original() {
        let m: CollectedMessage = serde_json::from_str(
            r#"{"message_id":1,"text":"t","attachment_file_ids":[],"received_at":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        assert_eq!(m.edited_at, 0);
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, m, t0());
        assert_eq!(st.replace_message_text_implicit(3, 111, 1, "x", 1, t0()), ReplaceOutcome::Replaced);
    }

    #[test]
    fn an_edit_outside_any_batch_changes_nothing() {
        let (_d, st) = store();
        // 沒有批次 → false。
        assert_eq!(st.replace_message_text_implicit(3, 111, 1, "x", 0, t0()), ReplaceOutcome::Missed);
        // 有批次但 message_id 不在裡面 → false，批次原封不動。
        st.offer_implicit(3, -1001, None, 111, msg(1, "原文", t0()), t0());
        assert_eq!(st.replace_message_text_implicit(3, 111, 99, "x", 0, t0()), ReplaceOutcome::Missed);
        assert_eq!(st.get_implicit(3, 111).unwrap().messages[0].text, "原文");
        // explicit 批次也不受 implicit 編輯波及。
        st.start(4, -1001, None, 111, t0());
        st.collect(4, 111, msg(5, "explicit 的", t0()), t0());
        assert_eq!(st.replace_message_text_implicit(4, 111, 5, "不該改到", 0, t0()), ReplaceOutcome::Missed);
        assert_eq!(st.get(4).unwrap().messages[0].text, "explicit 的");
    }

    /// 安靜判定：`now - last_activity >= debounce`。新訊息把 last_activity
    /// 推走，睡醒的舊 task 看到 false 就收手——這是「連發不觸發」的核心。
    #[test]
    fn quiet_is_measured_from_last_activity() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "a", t0()), t0());
        let s = st.get_implicit(3, 111).unwrap();
        assert!(!s.is_quiet(t0() + Duration::seconds(4), 5), "4 秒還不夠安靜");
        assert!(s.is_quiet(t0() + Duration::seconds(5), 5), "滿 5 秒就該送");

        // 第二則在 4 秒時進來 → 時鐘重來。
        let t4 = t0() + Duration::seconds(4);
        st.offer_implicit(3, -1001, None, 111, msg(2, "b", t4), t4);
        let s = st.get_implicit(3, 111).unwrap();
        assert!(
            !s.is_quiet(t0() + Duration::seconds(6), 5),
            "第一則的 5 秒到了，但第二則把時鐘推走了"
        );
        assert!(s.is_quiet(t4 + Duration::seconds(5), 5));
    }

    /// 99% 情境：單則、安靜 5 秒、沒踢人 → 必須跟今天的 dispatch **完全同形**
    /// ——原文、原附件、沒有「合併」header。帶了 header，每一則日常訊息都會
    /// 多一段 agent 看得到的雜訊。
    #[test]
    fn a_single_survivor_batch_dispatches_verbatim() {
        let (_d, st) = store();
        st.offer_implicit(
            3,
            -1001,
            None,
            111,
            CollectedMessage {
                message_id: 1,
                text: "只有這一則".into(),
                attachment_file_ids: vec!["file-a".into()],
                received_at: t0(),
            edited_at: 0,
            },
            t0(),
        );
        let s = st.finish_implicit(3, 111).unwrap();
        let (text, files) = implicit_dispatch_payload(&s, 0);
        assert_eq!(text, "只有這一則", "不能帶合併 header");
        assert_eq!(files, vec!["file-a".to_string()]);
        assert!(!text.contains("合併"), "{text}");
    }

    /// 但一旦有踢除（2 則刪到剩 1），或本來就是多則，就要走合併器——agent
    /// 需要則數與時間戳才能分辨「第 3 則是修正還是補充」。
    #[test]
    fn a_real_batch_or_a_kicked_batch_goes_through_the_merger() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "第一則", t0()), t0());
        st.offer_implicit(3, -1001, None, 111, msg(2, "第二則", t0()), t0());
        let mut s = st.finish_implicit(3, 111).unwrap();

        let (text, _) = implicit_dispatch_payload(&s, 0);
        assert!(text.contains("2 則訊息合併"), "多則要走合併器: {text}");

        s.remove_message(2);
        let (text, _) = implicit_dispatch_payload(&s, 1);
        assert!(
            text.contains("1 則訊息合併"),
            "踢過人的單則仍走合併器，讓 agent 看得出批次形狀: {text}"
        );
    }

    /// `debounce_seconds = 0` 是整個功能的總開關：不是「0 秒後送」，是
    /// 「hook 完全不啟動」。
    #[test]
    fn zero_debounce_means_the_feature_is_off() {
        assert_eq!(debounce_window(0), None, "0 = 關，連 hook 都不進");
        assert_eq!(
            debounce_window(5),
            Some(std::time::Duration::from_secs(5)),
            "預設 5 秒"
        );
    }

    // ---- runner 呼叫點守衛（repo 血訓：測了函式沒測呼叫點 = 假守衛）----

    /// 取 `needle` 起、到下一個頂層 fn 定義為止的原始碼片段。
    /// The source with every whole-line `//` comment (also `///`, `//!`) dropped:
    /// a call that has been commented out must not satisfy a call-site guard.
    fn without_comment_lines(src: &str) -> String {
        src.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn fn_body<'a>(body: &'a str, needle: &str) -> &'a str {
        let start = body
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} 應存在"));
        let tail = &body[start + needle.len()..];
        let end = [tail.find("\nasync fn "), tail.find("\nfn ")]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(tail.len());
        &tail[..end]
    }

    /// 呼叫端守衛：一般訊息路徑必須在最終 dispatch 之前先問 implicit
    /// debounce，而且要在 mention routing 之後。
    ///
    /// 位置就是規格：hook 放在 handle_message 尾端，所有排除項（指令、
    /// model_auth、R32 reply、explicit 攔截、tag-only-humans drop）都已經
    /// return，text 也已含 mention preamble。把它移走或移錯位置，整個功能
    /// 不存在或漏接排除項——而 store 測試全數還是綠的。
    #[test]
    fn the_plain_message_path_offers_to_the_implicit_debounce() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let start = body.find("async fn handle_message(").expect("handle_message 應存在");
        let hm = &body[start..];
        let end = hm
            .find("\nasync fn dispatch_inbound_unit(")
            .expect("dispatch_inbound_unit 應存在");
        let hm = &hm[..end];

        let mention = hm.find("route_mentions(&services").expect("mention routing 應存在");
        let hook = hm
            .find("offer_to_implicit_debounce(")
            .expect("handle_message 尾端要有 implicit hook");
        let final_dispatch = hm
            .find("dispatch_inbound_unit(bot, msg, services, text, attachment_file_ids, Vec::new(), None, None, None)")
            .expect("一般訊息的最終 dispatch 應存在");
        assert!(mention < hook, "hook 要在 mention routing 之後，text 才帶得到 preamble");
        assert!(hook < final_dispatch, "hook 要在最終 dispatch 之前，否則訊息照舊立刻觸發");
    }

    /// `debounce_seconds = 0` 的守衛要在 wrapper 第一步：連 store 都不碰、
    /// 連 👀 都不貼，訊息走原路。
    #[test]
    fn the_hook_stands_down_when_debounce_is_zero() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let f = fn_body(body, "async fn offer_to_implicit_debounce(");
        let gate = f
            .find("debounce_window(services.routing_config.debounce_seconds)")
            .expect("wrapper 要先問總開關");
        let store = f.find("offer_implicit(").expect("wrapper 要真的去 offer");
        assert!(gate < store, "開關要在碰 store 之前檢查");
    }

    /// close 的臨界區：carriers lock 裡先看批次在不在、安不安靜，然後才
    /// finish。get→finish 都在同一把鎖下，offer 也拿同一把——否則 offer 擠進
    /// finish 的 load 與 remove 之間，那則訊息就被刪掉而永遠沒 dispatch。
    #[test]
    fn the_close_checks_quiet_and_finishes_under_the_carrier_lock() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let f = fn_body(body, "async fn close_implicit_batch(");
        let lock = f.find("implicit_carriers.lock()").expect("close 要拿 carrier 鎖");
        let quiet = f.find(".is_quiet(").expect("close 要判安靜，否則連發也會被切斷");
        let finish = f.find("finish_implicit(").expect("close 要真的關批");
        assert!(lock < quiet && quiet < finish, "順序：鎖 → 安靜判定 → finish");
        assert!(
            f.contains("carriers.remove("),
            "close 要把 carrier 收走，否則 map 無限成長"
        );

        let wrapper = fn_body(body, "async fn offer_to_implicit_debounce(");
        assert!(
            wrapper.contains("implicit_carriers.lock()"),
            "offer 要拿同一把鎖，才擠不進 finish 的 load/remove 之間"
        );
        assert!(wrapper.contains("carriers.insert("), "offer 要放 carrier 進 map");
    }

    /// §1 加值：close 時 probe 每則訊息（重設同一顆 👀，活著的訊息視覺無變化、
    /// 已刪的回 API error）→ 踢出已刪的 → 全踢光就靜默收攤，不 dispatch。
    #[test]
    fn the_close_probes_deletions_and_bails_when_everything_died() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let f = fn_body(body, "async fn close_implicit_batch(");
        let probe = f
            .find("probe_deleted_messages(")
            .expect("close 要透過共用 helper probe 每則訊息");
        let kick = f.find(".remove_message(").expect("probe 失敗的要踢出");
        let empty = f.find("messages.is_empty()").expect("全踢光要收攤");
        let payload = f
            .find("implicit_dispatch_payload(")
            .expect("送出的內容要走共用 payload（單則 bypass 在裡面）");
        assert!(probe < kick, "先 probe 再踢");
        assert!(
            empty < payload,
            "空批的檢查要在組 payload 之前——全刪 = 他收回了問題，不能照樣送"
        );

        let helper = fn_body(body, "async fn probe_deleted_messages(");
        assert!(helper.contains("set_message_reaction("), "helper 要真的打 TG probe");
        assert!(
            helper.contains("probe_says_deleted("),
            "helper 要分辨 API 拒絕與網路抖動"
        );
    }

    /// 到頂 30 不是 hold：CapReached 要當場 close dispatch，第 31 則開新批。
    #[test]
    fn cap_reached_closes_the_implicit_batch_immediately() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let f = fn_body(body, "async fn offer_to_implicit_debounce(");
        let arm = f.find("ImplicitOffer::CapReached").expect("要接 CapReached");
        let close = f.find("close_implicit_batch(").expect("到頂要當場關批送出");
        assert!(arm < close, "close 要在 CapReached 分支裡");
    }

    /// 安靜倒數：Held 之後要 spawn 一個睡 `debounce_window` 的 task，醒來用
    /// respect_quiet=true 去 close——新訊息推走 last_activity 時它要自動收手。
    #[test]
    fn a_quiet_check_is_armed_per_held_message() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let wrapper = fn_body(body, "async fn offer_to_implicit_debounce(");
        assert!(
            wrapper.contains("spawn_implicit_quiet_check("),
            "Held 之後要有人倒數，否則批次永遠不會送"
        );
        let f = fn_body(body, "fn spawn_implicit_quiet_check(");
        assert!(f.contains("sleep(window)"), "要睡滿 debounce 視窗");
        assert!(
            f.contains("close_implicit_batch(&bot, &services, lane, user_id, true)"),
            "醒來要用 respect_quiet=true 收批——直接硬關會把還在打字的批切斷"
        );
    }

    /// 重啟守衛：批次在磁碟上活過重啟，但 quiet-check 的 sleeper 不會。
    /// 啟動時要掃 open_sessions 把 implicit 的倒數重新掛上，否則重啟前
    /// 打到一半的訊息會躺到 10 分鐘 sweeper 才送——看起來就像 kage 吞了它。
    #[test]
    fn a_restart_respawns_the_implicit_quiet_checks() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        // 只掃 run_teloxide 本體。掃到檔案尾端會連 respawn 的「定義」都算數，
        // 呼叫點被拔掉時測試照綠——第一輪突變就是這樣抓到這條假守衛的。
        let run = fn_body(body, "pub async fn run_teloxide");
        assert!(
            run.contains("respawn_implicit_debounce("),
            "run_teloxide 要重掛 implicit 倒數"
        );
        let f = fn_body(body, "fn respawn_implicit_debounce(");
        assert!(f.contains("open_sessions()"), "要從磁碟掃回未關的批");
        assert!(
            f.contains("Mode::Implicit"),
            "只重掛 implicit——explicit 有自己的卡片與 sweeper"
        );
        assert!(f.contains("spawn_implicit_quiet_check("), "掃到的要真的掛上倒數");
    }

    /// sweeper backstop 要分 mode：implicit 用 close（帶鎖、無卡片），
    /// explicit 走原路但改用 store_key 關檔。
    #[test]
    fn the_sweeper_routes_implicit_sessions_through_the_locked_close() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        // 同上：只掃 run_teloxide 本體，不然 close_implicit_batch 的定義
        // 也會讓 contains 永遠為真。
        let run = fn_body(body, "pub async fn run_teloxide");
        assert!(run.contains("Mode::Implicit"), "sweeper 要認得 implicit session");
        assert!(
            run.contains("close_implicit_batch("),
            "implicit 的逾時要走同一個帶鎖 close，否則跟 quiet-check 賽跑會雙重送出"
        );
        assert!(
            run.contains("store_key()"),
            "explicit 的逾時要用 store_key 關檔，不能再假設 key == lane"
        );
    }

    /// close 有 carrier 時要走 dispatch_inbound_unit：批內訊息跟著 anchor
    /// 走進度（📥→🤔→👍）、身分用收集者本人；無 carrier（重啟後）fallback
    /// 走 sessionless 直送 pipeline——兩條路都要真的接上。
    #[test]
    fn the_close_dispatches_with_the_collectors_identity_or_falls_back() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let f = fn_body(body, "async fn close_implicit_batch(");
        assert!(
            f.contains(".map(|m| (session.user_id, m.message_id))"),
            "anchor 要用收集者本人的 user_id + 他自己的最後一則"
        );
        assert!(f.contains("collected_refs"), "批內訊息要併進 ProgressTracker");
        assert!(f.contains("dispatch_inbound_unit("), "有 carrier 要走既有 dispatch");
        assert!(
            f.contains("dispatch_collected_sessionless("),
            "重啟後沒 carrier 也要送得出去，不能讓那批消失"
        );
    }

    /// preflight（/deploy、/restart 的「有人打字到一半」守衛）與 10 分鐘
    /// backstop sweeper 都吃 open_sessions()/expired()——implicit 批次必須
    /// 自動被涵蓋，不用另寫一套。
    #[test]
    fn implicit_sessions_are_visible_to_the_preflight_and_the_sweeper() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "a", t0()), t0());
        st.start(4, -1001, None, 111, t0() + Duration::minutes(1));
        st.collect(4, 111, msg(2, "b", t0() + Duration::minutes(1)), t0() + Duration::minutes(1));

        let open = st.open_sessions();
        assert_eq!(open.len(), 2, "preflight 兩種批次都要看得到");
        assert_eq!(open[0].mode, Mode::Implicit);

        let due = st.expired(t0() + Duration::minutes(11));
        assert_eq!(due.len(), 2, "sweeper backstop 也要掃得到 implicit");
        assert!(due.iter().any(|s| s.mode == Mode::Implicit));
        assert_eq!(
            due.iter().find(|s| s.mode == Mode::Implicit).unwrap().store_key(),
            "3-u111",
            "sweeper 要拿 key 去關批，拿 lane 會關到 explicit 的檔"
        );
    }

    /// §1 加值：視窗內編輯 → 替換內容。dptree 原本根本不接 edited_message
    /// update（編輯的訊息完全被忽略），所以要同時守「有接 branch」與
    /// 「branch 指到對的處理函式」。
    #[test]
    fn the_dptree_wires_the_edited_message_branch() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let f = fn_body(body, "fn kage_update_handler()");
        assert!(
            f.contains("Update::filter_edited_message()"),
            "沒接 branch = 編輯照舊被忽略，整個加值不存在"
        );
        assert!(
            f.contains("handle_edited_message_update"),
            "branch 要指到編輯處理函式"
        );
    }

    /// 編輯處理的 TG-free 核心（absorb）：兩道守衛（總開關、registered
    /// user）→ 在鎖裡替換 → 不在批次內回 None（＝現狀）。行為本身另有
    /// functional test（teloxide_runner::handler_container_tests）拿真 store
    /// 打——字串測試抓得到「刪除」抓不到「死碼」，第一輪突變就示範過了。
    #[test]
    fn an_edit_inside_the_window_replaces_and_rearms() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let f = without_comment_lines(fn_body(body, "fn absorb_edited_message("));
        let gate = f.find("debounce_window(").expect("編輯路徑也要吃總開關");
        let registered = f.find("is_registered_user(").expect("陌生人的編輯不能碰 store");
        let replace = f
            .find("replace_message_text_implicit(")
            .expect("要替換內容");
        let bail = f.find("if !replaced").expect("不在批次內要原樣忽略");
        assert!(gate < replace && registered < replace, "兩道守衛要在替換之前");
        assert!(replace < bail, "替換之後才判定要不要退");
        assert!(
            f.contains("implicit_carriers.lock()"),
            "替換要在 carriers 鎖裡，才不會擠進 close 的 load/remove 之間"
        );

        // handler 這層：absorb 說有替換，才貼 👀、重掛倒數（Review ：handler 經
        // absorb_edit_when_ready 試套用，它每一次都走 absorb）。
        let when = without_comment_lines(fn_body(body, "async fn absorb_edit_when_ready("));
        assert!(when.contains("absorb_edited_message("), "每次試都走 absorb");
        let h = without_comment_lines(fn_body(body, "async fn handle_edited_message("));
        let absorb = h.find("absorb_edit_when_ready(").expect("handler 要走 absorb");
        let respawn = h
            .find("spawn_implicit_quiet_check(")
            .expect("編輯要重掛倒數——他還在想，倒數要重來");
        assert!(absorb < respawn, "先替換成功，才有資格重掛");
    }

    /// §1 決策 6：相簿 flush 之後先 offer 給 debounce——整本相簿＝一則
    /// CollectedMessage（合併 caption＋全部 file_id、carrier=首張），Held
    /// 就不再往下送。相簿路徑繞過 handle_message 尾巴，漏接這裡等於相簿
    /// 永遠即時觸發、跟後補的文字說明合不起來。
    #[test]
    fn a_flushed_album_is_offered_to_the_debounce_as_one_message() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let f = fn_body(body, "async fn dispatch_media_group(");
        let offer = f
            .find("offer_to_implicit_debounce(")
            .expect("相簿也要進 debounce");
        let dispatch = f
            .find("dispatch_inbound_unit(bot, lead, services, merged_text, file_ids, Vec::new(), None, None, None)")
            .expect("原 dispatch 尾巴應存在");
        assert!(offer < dispatch, "offer 要在 dispatch 之前，Held 就不再往下送");
    }

    /// 復活而不是丟棄：quiet-check task 全滅（理論上只剩 sweeper 沒醒的窗口）
    /// 時，過期的 implicit 批次遇到新訊息要把新訊息併進去、時鐘重來——
    /// 蓋掉舊檔等於把他打過的字無聲丟掉，是本 repo 最忌諱的失敗形。
    #[test]
    fn an_expired_implicit_batch_is_revived_not_replaced() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "十分鐘前的", t0()), t0());
        let later = t0() + Duration::minutes(11);
        assert_eq!(
            st.offer_implicit(3, -1001, None, 111, msg(2, "剛剛的", later), later),
            ImplicitOffer::Held { count: 2 },
            "舊批要留著一起送，不能被新批蓋掉"
        );
        let s = st.get_implicit(3, 111).unwrap();
        assert_eq!(s.last_activity, later, "復活後時鐘從新訊息起算");
    }


    #[test]
    fn a_multimsg_inside_the_window_upgrades_the_waiting_batch() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "第一則", t0()), t0());
        st.offer_implicit(3, -1001, None, 111, msg(2, "第二則", t0()), t0());

        assert_eq!(st.start(3, -1001, None, 111, t0()), Started::Fresh);
        assert_eq!(st.upgrade_implicit_to_explicit(3, 111, t0()), 2, "要回報帶走了兩則");

        let s = st.get(3).expect("explicit 收集要存在");
        assert_eq!(s.mode, Mode::Explicit);
        let texts: Vec<&str> = s.messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, vec!["第一則", "第二則"], "依原順序轉入");

        // implicit 沒了：睡醒的 quiet-check 與 sweeper 都拿到 None 收手，
        // 不可能再提前 dispatch。
        assert!(st.get_implicit(3, 111).is_none());
        assert!(st.finish_implicit(3, 111).is_none(), "計時器那邊要拿到 None");

        // 之後完全等同一開始就手動 /multimsg：繼續收、/done 收單。
        assert_eq!(
            st.collect(3, 111, msg(3, "第三則", t0()), t0()),
            Collected::Held { count: 3 }
        );
        assert_eq!(st.finish(3).unwrap().messages.len(), 3);
    }

    #[test]
    fn an_upgrade_never_merges_into_someone_elses_collection() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        st.collect(3, 111, msg(1, "小橙先開的", t0()), t0());
        st.offer_implicit(3, -1001, None, 222, msg(2, "小藍等待中的一", t0()), t0());
        st.offer_implicit(3, -1001, None, 222, msg(3, "小藍等待中的二", t0()), t0());

        // 指令路徑照樣回報「已經在收集中」；變的是它後面那步升級會拒絕。
        assert_eq!(st.start(3, -1001, None, 222, t0()), Started::AlreadyOpen { count: 1 });
        assert_eq!(st.upgrade_implicit_to_explicit(3, 222, t0()), 0, "別人的收集：一則都不能併");

        let s = st.get(3).unwrap();
        let texts: Vec<&str> = s.messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, vec!["小橙先開的"], "小橙的收集原封不動");
        assert_eq!(s.user_id, 111);
        let waiting = st.get_implicit(3, 222).expect("小藍的等待批要留在原地，之後照常安靜收單");
        assert_eq!(waiting.messages.len(), 2);
    }

    /// 邊界：沒有等待批（含 debounce_seconds=0 的世界，implicit 根本不存在）
    /// → 回 0，且 explicit 一個位元都不能動——N=0 時 /multimsg 必須與今天
    /// byte-identical。
    #[test]
    fn an_upgrade_without_a_waiting_batch_changes_nothing() {
        let (_d, st) = store();
        // 連 explicit 都還沒有：不能無中生有一個 session 檔。
        assert_eq!(st.upgrade_implicit_to_explicit(3, 111, t0()), 0);
        assert!(st.get(3).is_none(), "沒批可轉不能生出 explicit 檔");

        st.start(3, -1001, None, 111, t0());
        st.collect(3, 111, msg(1, "既有的", t0()), t0());
        let before = st.get(3).unwrap();
        assert_eq!(st.upgrade_implicit_to_explicit(3, 111, t0() + Duration::seconds(3)), 0);
        assert_eq!(st.get(3).unwrap(), before, "沒批可轉時 explicit 原封不動");

        // 磁碟上的空 implicit 殘檔（offer 不會留下這種東西）：垃圾要清掉，
        // 但 explicit 側一樣不能無中生有。
        let (d2, st2) = store();
        let empty = Session {
            lane: 3,
            mode: Mode::Implicit,
            chat_id: -1001,
            thread_id: None,
            user_id: 111,
            started_at: t0(),
            last_activity: t0(),
            prompt_message_id: None,
            messages: Vec::new(),
        };
        std::fs::create_dir_all(d2.path().join("multimsg")).unwrap();
        std::fs::write(
            d2.path().join("multimsg").join("3-u111.json"),
            serde_json::to_vec_pretty(&empty).unwrap(),
        )
        .unwrap();
        assert_eq!(st2.upgrade_implicit_to_explicit(3, 111, t0()), 0);
        assert!(st2.get(3).is_none(), "空批不能無中生有 explicit 檔");
        assert!(st2.get_implicit(3, 111).is_none(), "空殘檔要清掉");
    }

    /// 邊界：只轉下指令那個 user 自己的批次。同 lane 另一個人等待中的訊息
    /// 是他自己的一輪——搬走等於拿別人的授權替他發問。
    #[test]
    fn an_upgrade_takes_only_the_callers_own_batch() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "小橙的", t0()), t0());
        st.offer_implicit(3, -1001, None, 222, msg(2, "小藍的", t0()), t0());

        st.start(3, -1001, None, 111, t0());
        assert_eq!(st.upgrade_implicit_to_explicit(3, 111, t0()), 1);

        let s = st.get(3).unwrap();
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.messages[0].text, "小橙的");
        let hers = st.get_implicit(3, 222).expect("小藍的批次要原地不動");
        assert_eq!(hers.messages[0].text, "小藍的");
    }

    /// 持久化：升級結果落盤。重啟回來的是 explicit 收集（檔名 = bare lane、
    /// mode = Explicit），implicit 檔已刪——respawn 只重掛 Mode::Implicit 的
    /// 倒數，所以這批不會再被任何 quiet-check 提前送出，等 /done 收單。
    #[test]
    fn an_upgraded_batch_survives_a_restart_as_explicit() {
        let d = tempfile::TempDir::new().unwrap();
        {
            let st = MultiMsgStore::new(d.path());
            st.offer_implicit(
                3,
                -1001,
                None,
                111,
                CollectedMessage {
                    message_id: 1,
                    text: "檔案的敘述".into(),
                    attachment_file_ids: vec!["file-a".into()],
                    received_at: t0(),
            edited_at: 0,
                },
                t0(),
            );
            st.start(3, -1001, None, 111, t0());
            st.upgrade_implicit_to_explicit(3, 111, t0());
        }
        let dir = d.path().join("multimsg");
        assert!(dir.join("3.json").exists(), "升級後要落在 explicit 檔");
        assert!(
            !dir.join("3-u111.json").exists(),
            "implicit 檔要刪掉，否則重啟 respawn 又掛回倒數"
        );

        let st2 = MultiMsgStore::new(d.path());
        let s = st2.get(3).expect("重啟後收集要還在");
        assert_eq!(s.mode, Mode::Explicit, "respawn 出來的要是 explicit collection");
        assert_eq!(s.messages[0].text, "檔案的敘述");
        assert_eq!(
            s.messages[0].attachment_file_ids,
            vec!["file-a".to_string()],
            "附件要跟著走"
        );
        assert!(st2.get_implicit(3, 111).is_none());
        let open = st2.open_sessions();
        assert_eq!(open.len(), 1, "preflight 只該看到一批");
        assert_eq!(open[0].mode, Mode::Explicit);
    }

    /// 升級不丟訊息，即使合併後超過上限——寧可 32 則一次送，也不能無聲丟掉
    /// 他打過的字。之後的 collect 照 HeldAtCap 擋新訊息即可。
    #[test]
    fn an_upgrade_never_drops_messages_even_past_the_cap() {
        let (_d, st) = store();
        st.start(3, -1001, None, 111, t0());
        for i in 1..=29 {
            st.collect(3, 111, msg(i, "x", t0()), t0());
        }
        for i in 30..=32 {
            st.offer_implicit(3, -1001, None, 111, msg(i, "等待中的", t0()), t0());
        }
        assert_eq!(st.upgrade_implicit_to_explicit(3, 111, t0()), 3);
        assert_eq!(st.get(3).unwrap().messages.len(), 32, "一則都不能少");
        assert_eq!(
            st.collect(3, 111, msg(99, "多的", t0()), t0()),
            Collected::HeldAtCap { count: 32 },
            "超額批之後照上限規則擋新訊息"
        );
    }

    /// 防禦：呼叫順序錯了（沒先 start）也不能把批次弄丟——upgrade 自己生出
    /// explicit 收集。implicit 檔已在第一步移除，這裡退場就是無聲吃掉整批，
    /// 正是本模組存在要防的失敗形。
    #[test]
    fn an_upgrade_with_no_explicit_session_still_rescues_the_batch() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, Some(77), 111, msg(1, "不能消失", t0()), t0());
        assert_eq!(st.upgrade_implicit_to_explicit(3, 111, t0()), 1);

        let s = st.get(3).expect("沒有 explicit 也要生一個出來裝");
        assert_eq!(s.mode, Mode::Explicit);
        assert_eq!(s.chat_id, -1001, "chat 要從 implicit 帶過來，sweeper 才找得到路");
        assert_eq!(s.thread_id, Some(77));
        assert_eq!(s.user_id, 111);
        assert_eq!(s.messages[0].text, "不能消失");
        assert!(st.get_implicit(3, 111).is_none());
    }

    /// ack 那一句要講清楚帶進了幾則——他要知道剛剛打的字沒有不見。
    #[test]
    fn the_upgrade_note_counts_what_came_along() {
        let t = upgrade_note_text(3);
        assert!(t.contains("已把等待中的 3 則帶進收集"), "{t}");
    }

    /// 呼叫端守衛：`/multimsg` 的 Start 必須走升級核心，而核心要先 start、
    /// 再在 carriers 鎖裡升級。順序錯：升級先跑會自己建出 explicit 檔，
    /// 新開單被誤判成 AlreadyOpen；不拿鎖則會擠進 quiet-check close 的
    /// load→remove 之間，批次不是雙送就是消失。
    #[test]
    fn the_start_command_pulls_the_waiting_batch_into_the_collection() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];

        let h = fn_body(body, "async fn handle_multimsg_command(");
        let core = h.find("start_multimsg_collection(").expect("Start 要走升級核心");
        let gate = h.find("if carried > 0").expect("N=0 要原樣 ack，一個字都不能多");
        let ack = h.find("upgrade_note_text(").expect("要告知帶進了幾則");
        assert!(core < gate && gate < ack, "先升級，N>0 才多說那一句");
        assert!(
            h.contains("refresh_multimsg_card(bot, msg, services, carried, at_cap)"),
            "Fresh 卡片要從帶進來的則數起跳，不能永遠顯示 0"
        );
        assert!(
            h.contains("count + carried"),
            "AlreadyOpen 的數字要含剛併入的——『重來會丟掉 N 則』不能低報"
        );

        let f = fn_body(body, "fn start_multimsg_collection(");
        let start = f.find(".start(").expect("要先開 explicit");
        let lock = f.find("implicit_carriers.lock()").expect("升級要拿 carriers 鎖");
        let upgrade = f.find("upgrade_implicit_to_explicit(").expect("要真的呼叫升級");
        assert!(start < lock && lock < upgrade, "順序：start → 鎖 → 升級");
        assert!(f.contains("carriers.remove("), "升級後要收走 carrier，否則 map 洩漏");
    }


    #[test]
    fn the_upgrade_button_round_trips_through_callback_data() {
        let data = MultiMsgCallback::Upgrade.to_data();
        assert_eq!(MultiMsgCallback::from_data(&data), Some(MultiMsgCallback::Upgrade));
        for other in [
            MultiMsgCallback::Done,
            MultiMsgCallback::Cancel,
            MultiMsgCallback::Restart,
        ] {
            assert_ne!(other.to_data(), data, "不能跟既有按鈕撞 callback_data");
        }
    }

    #[test]
    fn the_debounce_card_tells_the_truth_about_the_window() {
        let t = implicit_card_text(5);
        assert!(t.contains("5 秒"), "{t}");
        assert!(!t.contains("思考"), "窗內不能宣稱在思考：{t}");
        assert!(implicit_card_text(8).contains("8 秒"), "秒數要讀 config，不能寫死 5");
        assert_eq!(IMPLICIT_CARD_BUTTON, "📥 還沒說完");
        let up = upgraded_card_text(2, 2, false);
        assert!(up.starts_with(&upgrade_note_text(2)), "{up}");
        assert!(up.contains("已有 2 則"), "{up}");
        for toast in [UPGRADE_TOO_LATE, UPGRADE_NOT_OWNER, UPGRADE_LANE_BUSY] {
            assert!(!toast.is_empty());
        }
    }

    /// 卡片落地時間才是視窗起點：記卡片 id 的同時把安靜時鐘推到 now。
    #[test]
    fn setting_the_card_restarts_the_quiet_clock_from_the_card() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "第一則", t0()), t0());
        let landed = t0() + Duration::milliseconds(800);
        assert!(st.set_implicit_card(3, 111, 900, landed));
        let s = st.get_implicit(3, 111).unwrap();
        assert_eq!(s.prompt_message_id, Some(900), "卡片 id 要落盤，重啟後才接得回去");
        assert_eq!(s.last_activity, landed);
        // 從訊息算 5 秒已到、從卡片算還沒到 → 還不能收單。
        assert!(!s.is_quiet(t0() + Duration::seconds(5), 5), "要以卡片落地時間為準");
        assert!(s.is_quiet(landed + Duration::seconds(5), 5));
        // 沒有等待批（卡片還在飛、批次已收單）→ false，不能無中生有。
        assert!(!st.set_implicit_card(3, 222, 901, landed));
        assert!(st.get_implicit(3, 222).is_none());
    }

    /// 按鈕只帶卡片 id；要從卡片找回批次和擁有者，而且不能撈到 explicit 的卡。
    #[test]
    fn a_card_finds_exactly_its_own_implicit_batch() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "小橙的", t0()), t0());
        st.set_implicit_card(3, 111, 900, t0());
        st.offer_implicit(3, -1001, None, 222, msg(2, "小藍的", t0()), t0());
        st.set_implicit_card(3, 222, 901, t0());
        // 另一個 lane 的 explicit 卡片剛好同號：不算。
        st.start(4, -1001, None, 111, t0());
        st.set_prompt_message(4, 900);

        assert_eq!(st.find_implicit_by_card(3, 900).map(|s| s.user_id), Some(111));
        assert_eq!(st.find_implicit_by_card(3, 901).map(|s| s.user_id), Some(222));
        assert!(st.find_implicit_by_card(3, 902).is_none(), "不存在的卡");
        assert!(st.find_implicit_by_card(4, 900).is_none(), "explicit 的卡不算");
        // 收單後找不到 → adapter 回「這批已經送出了」。
        st.finish_implicit(3, 111);
        assert!(st.find_implicit_by_card(3, 900).is_none());
    }

    /// 升級時 debounce 卡片要跟進 explicit（沒卡才帶）：按鈕路徑原地改寫、
    /// 指令路徑 refresh 時刪掉——都不會留一張帶死按鈕的卡。
    #[test]
    fn the_card_rides_along_into_a_fresh_collection_only() {
        let (_d, st) = store();
        st.offer_implicit(3, -1001, None, 111, msg(1, "第一則", t0()), t0());
        st.set_implicit_card(3, 111, 900, t0());
        assert_eq!(st.start(3, -1001, None, 111, t0()), Started::Fresh);
        assert_eq!(st.upgrade_implicit_to_explicit(3, 111, t0()), 1);
        assert_eq!(st.get(3).unwrap().prompt_message_id, Some(900), "新收集沒卡→帶入");

        let (_d2, st2) = store();
        st2.start(3, -1001, None, 111, t0());
        st2.set_prompt_message(3, 777);
        st2.offer_implicit(3, -1001, None, 111, msg(1, "第一則", t0()), t0());
        st2.set_implicit_card(3, 111, 900, t0());
        assert_eq!(st2.upgrade_implicit_to_explicit(3, 111, t0()), 1);
        assert_eq!(st2.get(3).unwrap().prompt_message_id, Some(777), "已有卡→保留原卡");
    }

    // ---- adapter call-site guards (production body of teloxide_runner.rs) ----

    fn runner_body() -> &'static str {
        let src = include_str!("teloxide_runner.rs");
        &src[..src.find("#[cfg(test)]").unwrap_or(src.len())]
    }

    /// 呼叫端守衛：第一則一到就要發卡，而且卡要接回批次（存 id＋重算時鐘）。
    /// 只在 store 加方法、adapter 沒呼叫，測試全綠而按鈕永遠不出現。
    #[test]
    fn the_offer_posts_the_card_once_per_batch_and_wires_it() {
        let body = runner_body();
        let offer = fn_body(body, "async fn offer_to_implicit_debounce");
        assert!(offer.contains("post_implicit_card("), "offer 要發卡");
        assert!(
            offer.contains("Held { count: 1 }"),
            "一批一張：只有開批的那一則發卡，之後的不再發"
        );
        let post = fn_body(body, "async fn post_implicit_card");
        assert!(post.contains("set_implicit_card("), "卡片 id 要寫回批次、時鐘從落地重算");
        assert!(post.contains("implicit_card_keyboard()"), "卡上要有按鈕");
        assert!(post.contains("reply_to_message_id("), "卡要掛在使用者那則下面");
        assert!(
            post.contains("implicit_carriers.lock()"),
            "寫回要在 offer/close 同一個臨界區，否則跟收單互踩"
        );
    }

    /// 呼叫端守衛：收單時卡片要交給 dispatch 當進度列（第一次 edit 自然拿掉
    /// 按鈕）；全刪或走 sessionless 時卡片要刪，不留死按鈕。
    #[test]
    fn the_close_hands_the_card_to_dispatch_or_takes_it_down() {
        let body = runner_body();
        let close = fn_body(body, "async fn close_implicit_batch");
        assert!(close.contains("let card = session.prompt_message_id;"), "要從 session 取卡");
        let call_at = close.find("dispatch_inbound_unit(").expect("close 要 dispatch");
        let call = &close[call_at..];
        let call = &call[..call.find(".await").expect("dispatch 呼叫要 await")];
        assert!(call.contains("card,"), "卡片要當 status_card 傳進 dispatch：{call}");
        let dropped = close
            .find("implicit batch fully deleted")
            .expect("全刪分支應存在");
        let until_return = &close[dropped..];
        let until_return = &until_return[..until_return.find("return;").unwrap()];
        assert!(until_return.contains(".delete("), "全刪時卡片要一起刪");
        let none_arm = close.find("None => {").expect("carrier None 分支應存在");
        let none_arm = &close[none_arm..];
        let none_arm = &none_arm[..none_arm.find("dispatch_collected_sessionless(").unwrap()];
        assert!(none_arm.contains(".delete("), "sessionless 沒進度列可接，卡片要刪");
    }

    /// 呼叫端守衛：dispatch 要把卡片種進 JobState 當 scratchpad，否則進度列
    /// 另發一則、卡片帶著按鈕永遠留著。
    #[test]
    fn dispatch_seeds_the_card_as_the_scratchpad() {
        let body = runner_body();
        let d = fn_body(body, "async fn dispatch_inbound_unit(");
        assert!(d.contains("status_card: Option<i32>"), "簽名要收卡片");
        let new_at = d.find("JobState::new()").expect("JobState 建立點");
        let after = &d[new_at..];
        let seed = after.find("set_scratchpad_msg_id(").expect("要把卡片種進 JobState");
        assert!(seed < 600, "種卡要緊跟在 JobState 建立之後，不能等第一次 upsert 發完新訊息才種");
        assert!(after[..seed].contains("status_card"), "種的要是傳進來的 status_card");
    }

    /// 呼叫端守衛：按鈕三種不生效（太晚／不是本人／別人在收集）都要在升級
    /// **之前**判掉，而且升級後卡片要原地變成收集卡。
    #[test]
    fn the_button_refuses_before_it_upgrades() {
        let body = runner_body();
        let click = fn_body(body, "async fn handle_multimsg_click");
        let arm_at = click.find("MultiMsgCallback::Upgrade =>").expect("Upgrade 分支應存在");
        let arm = &click[arm_at..];
        let upgrade = arm.find("start_multimsg_collection(").expect("按了要真的升級");
        for gate in ["UPGRADE_TOO_LATE", "UPGRADE_NOT_OWNER", "UPGRADE_LANE_BUSY"] {
            // The *use* of each toast, not the `use` line that imports it.
            let needle = format!(".text({gate})");
            let at = arm.find(&needle).unwrap_or_else(|| panic!("{gate} 要真的當 toast 送出"));
            assert!(at < upgrade, "{gate} 要判在升級之前");
        }
        assert!(arm.contains("find_implicit_by_card("), "批次和擁有者要從卡片找");
        assert!(arm.contains("!= uid"), "要拿按的人跟批次擁有者比");
        assert!(arm.contains("multimsg_card_keyboard()"), "升級後卡片要換成 完成／取消");
        assert!(arm.contains("upgraded_card_text("), "升級後卡片文字要原地改");
        assert!(arm.contains(".cancel("), "跟收單賽跑輸了要把空收集收回，不能吞下一則");
    }
}
