//! User controls for one LLM turn. A running PID is not proof of progress.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::Notify;
use tokio::time::Instant;

/// How long one turn may run before kage asks whether to go on. One number
/// for every dispatcher kind (`Vendor::turn_limit`). A turn a schedule started
/// has its job's limit instead ([`with_limit`]).
pub const TURN_LIMIT: Duration = Duration::from_secs(3 * 3600);
/// What a turn that is still working gets each time its limit comes up.
pub(crate) const EXTENSION: Duration = Duration::from_secs(600);
const RECENT: Duration = Duration::from_secs(120);
/// How long a turn that shows no sign of work waits for an answer before it
/// is stopped.
pub(crate) const GRACE: Duration = Duration::from_secs(60);
/// How long background work may go on in a turn that may run `limit`: four
/// hours, or an hour more than the turn when a scheduled job gave it longer.
/// Subagents running past it no longer count as activity, and the claude CLI
/// is told to stop waiting for them.
pub(crate) fn background_ceiling(limit: Duration) -> Duration {
    let hour = Duration::from_secs(3600);
    (hour * 4).max(limit.saturating_add(hour))
}
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Wait,
    Extended,
    Ask,
    Stop,
}
#[derive(Debug)]
struct Policy {
    deadline: Instant,
    last_activity: Option<Instant>,
    /// Since when a subagent has been running without a break.
    background_since: Option<Instant>,
    /// See [`background_ceiling`].
    background_ceiling: Duration,
    grace: bool,
}
impl Policy {
    fn new(now: Instant, limit: Duration) -> Self {
        Self {
            deadline: now + limit,
            last_activity: None,
            background_since: None,
            background_ceiling: background_ceiling(limit),
            grace: false,
        }
    }
    fn activity(&mut self, now: Instant) {
        self.last_activity = Some(now);
    }
    fn background(&mut self, running: bool, now: Instant) {
        if running {
            self.background_since.get_or_insert(now);
        } else {
            self.background_since = None;
        }
    }
    fn background_running(&self, now: Instant) -> bool {
        self.background_since
            .is_some_and(|s| now.saturating_duration_since(s) <= self.background_ceiling)
    }
    fn resume(&mut self, now: Instant) {
        self.deadline = self.deadline.max(now + EXTENSION);
        self.grace = false;
    }
    /// A person pressed continue: stack another [`EXTENSION`] on whatever is
    /// left, so each press moves the end point later.
    fn press(&mut self, now: Instant) {
        self.deadline = self.deadline.max(now) + EXTENSION;
        self.grace = false;
    }
    fn tick(&mut self, now: Instant) -> Decision {
        if now < self.deadline {
            return Decision::Wait;
        }
        if self.background_running(now)
            || self
                .last_activity
                .is_some_and(|last| now.saturating_duration_since(last) <= RECENT)
        {
            self.resume(now);
            return Decision::Extended;
        }
        if !self.grace {
            self.grace = true;
            self.deadline = now + GRACE;
            Decision::Ask
        } else {
            Decision::Stop
        }
    }
}
/// Taipei (UTC+8) wall-clock `HH:MM` of `remaining` from `wall`.
fn end_label(wall: chrono::DateTime<chrono::Utc>, remaining: Duration) -> String {
    let tw = chrono::FixedOffset::east_opt(8 * 3600).expect("UTC+8");
    let end = wall + chrono::Duration::from_std(remaining).unwrap_or_default();
    end.with_timezone(&tw).format("%H:%M").to_string()
}
#[derive(Debug, Default)]
struct State {
    budgets: usize,
    /// Buttons on screen that only a person can answer (see [`Control::hold`]).
    holds: usize,
    policy: Option<Policy>,
    cancelled: bool,
    timed_out: bool,
    terminal_notice: bool,
    notice: u64,
    message: String,
}
#[derive(Debug, Default)]
pub struct Control {
    state: Mutex<State>,
    wake: Notify,
}
struct CardView {
    version: u64,
    message: String,
    buttons: Option<bool>,
    waiting: bool,
    silent: bool,
    preserve: bool,
}
impl Control {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    fn card_view(&self) -> CardView {
        let s=self.state.lock().unwrap();
        let live=!s.cancelled && !s.timed_out && !s.terminal_notice;
        let buttons=live.then_some(s.notice>0);
        CardView {
            version:s.notice,
            message:if s.message.is_empty() { "正在處理這一輪。可隨時按中斷；已完成的操作不會自動復原。".into() } else {s.message.clone()},
            buttons,
            waiting:live && s.policy.as_ref().is_some_and(|p|p.grace),
            silent:buttons!=Some(true),
            preserve:s.notice>0,
        }
    }
    pub fn arm(&self, limit: Duration) {
        self.state
            .lock()
            .unwrap()
            .policy
            .get_or_insert_with(|| Policy::new(Instant::now(), limit));
    }
    pub fn activity(&self) {
        if let Some(p) = &mut self.state.lock().unwrap().policy {
            p.activity(Instant::now());
        }
    }
    /// Tell the turn whether subagents are still running. While they are,
    /// a quiet stdout is not idleness.
    pub fn background(&self, running: bool) {
        if let Some(p) = &mut self.state.lock().unwrap().policy {
            p.background(running, Instant::now());
        }
    }
    pub fn cancelled(&self) -> bool {
        self.state.lock().unwrap().cancelled
    }
    pub(crate) fn cancel(&self) {
        let mut s = self.state.lock().unwrap();
        s.cancelled = true;
        s.notice += 1;
        s.message = "正在中斷本輪，等待執行端停止。已完成的操作不會自動復原。".into();
        self.wake.notify_waiters();
    }
    fn resume(&self) -> bool {
        self.press_at(Instant::now(), chrono::Utc::now())
    }
    fn press_at(&self, now: Instant, wall: chrono::DateTime<chrono::Utc>) -> bool {
        let mut s = self.state.lock().unwrap();
        if s.cancelled || s.timed_out || s.terminal_notice { return false; }
        let Some(p) = &mut s.policy else { return false; };
        p.press(now);
        let end = end_label(wall, p.deadline.saturating_duration_since(now));
        s.notice += 1;
        s.message = format!("已確認繼續，將持續到 {end}；再按一次多 10 分鐘，仍可隨時中斷。");
        self.wake.notify_waiters();
        true
    }
    /// Stop the turn's clock while a button waits for a person.
    ///
    /// A permission card can sit unanswered overnight. The turn is not stuck
    /// and not idle by its own fault, so its time limit must not run out
    /// underneath the person: while any [`Hold`] is alive `tick` only ever
    /// says `Wait`. ⏹ still wins — cancellation is checked first.
    ///
    /// Dropping the last hold gives the turn at least [`EXTENSION`] from that
    /// moment, so an answer given at the very end of the limit is not followed
    /// by an immediate stop.
    pub(crate) fn hold(self: &Arc<Self>) -> Hold {
        let mut s = self.state.lock().unwrap();
        s.holds += 1;
        // "Answer within a minute or this stops" would now be false.
        let warned = s.policy.as_mut().is_some_and(|p| std::mem::take(&mut p.grace));
        if warned && !s.cancelled && !s.timed_out {
            s.notice += 1;
            s.message = "正在等權限按鈕的回覆，等待期間不計入時限；仍可隨時中斷。".into();
        }
        Hold(self.clone())
    }
    fn release(&self) {
        let mut s = self.state.lock().unwrap();
        s.holds = s.holds.saturating_sub(1);
        if s.holds == 0 {
            if let Some(p) = &mut s.policy {
                p.resume(Instant::now());
            }
        }
    }
    /// Resolves once the user has pressed ⏹ for this turn.
    pub(crate) async fn until_cancelled(&self) {
        loop {
            if self.cancelled() {
                return;
            }
            tokio::select! { _ = self.wake.notified() => {}, _ = tokio::time::sleep(Duration::from_millis(100)) => {} }
        }
    }
    fn tick(&self, now: Instant) -> Decision {
        let mut s = self.state.lock().unwrap();
        if s.cancelled || s.timed_out {
            return Decision::Stop;
        }
        if s.holds > 0 {
            return Decision::Wait;
        }
        let d = s
            .policy
            .as_mut()
            .map(|p| p.tick(now))
            .unwrap_or(Decision::Wait);
        match d {
            Decision::Extended => {
                let subagents = s.policy.as_ref().is_some_and(|p| p.background_running(now));
                s.notice += 1;
                s.message = if subagents {
                    "⏱ 到原定時限，子代理仍在執行，已延長 10 分鐘。可隨時中斷。".into()
                } else {
                    "⏱ 到原定時限，近期仍有模型輸出或工具活動，已延長 10 分鐘。繼續或中斷？".into()
                };
            }
            Decision::Ask => {
                s.notice += 1;
                s.message = "⏱ 到原定時限，目前沒有近期活動證據。按繼續可再等 10 分鐘；1 分鐘內未選擇就停止。".into();
            }
            Decision::Stop => {
                s.timed_out = true;
                s.terminal_notice = true;
                s.notice += 1;
                s.message = "等候已到期，正在確認執行端停止；請以後續結果為準。".into();
            },
            Decision::Wait => {}
        }
        d
    }
}
/// Alive while a button waits for a person; see [`Control::hold`].
pub(crate) struct Hold(Arc<Control>);
impl Drop for Hold {
    fn drop(&mut self) {
        self.0.release();
    }
}
tokio::task_local! { pub(crate) static CURRENT: Arc<Control>; }
tokio::task_local! { static LIMIT: Duration; }
/// Run `future` with `limit` as the time limit of every turn a dispatcher
/// starts inside it, in place of the dispatcher's own. Longer or shorter: a
/// scheduled job says how much time its turn needs (`bot::job_limit`).
///
/// A length, not an end point: a second turn in there (a retry, a question to
/// another agent) starts with the whole `limit` again, as it does in a
/// conversation.
pub(crate) async fn with_limit<F: std::future::Future>(limit: Duration, future: F) -> F::Output {
    LIMIT.scope(limit, future).await
}
/// The limit set by [`with_limit`] around here, when there is one.
pub fn given_limit() -> Option<Duration> {
    LIMIT.try_with(|limit| *limit).ok()
}
/// The time limit of the turn about to start: the one set by [`with_limit`],
/// else `own`.
///
/// Dispatchers ask here wherever they hand their own limit to a clock
/// (`Vendor::job_limit`). [`Budget`] does not ask on its own: a short call that
/// is not a turn can use the same clock, and has to keep its few seconds.
pub fn limit_or(own: Duration) -> Duration {
    given_limit().unwrap_or(own)
}
/// Run a side job with a clock of its own: `limit`, and no more.
///
/// Calls under one [`Control`] share its clock, so a side job started while a
/// turn is running would have that turn's time, however long that is. This
/// gives it a [`Control`] to itself. Nobody sees that one, so there is nobody
/// to ask and no extra time for one that is still busy; ⏹ on the turn it runs
/// beside still reaches it. With no turn around it, plain [`with_limit`],
/// which ends on time as well.
pub(crate) async fn beside<F: std::future::Future>(limit: Duration, future: F) -> F::Output {
    let Some(turn) = current() else {
        return with_limit(limit, future).await;
    };
    let own = Control::new();
    let work = CURRENT.scope(own.clone(), with_limit(limit, future));
    tokio::pin!(work);
    tokio::select! {
        biased;
        output = &mut work => return output,
        _ = turn.until_cancelled() => {}
        _ = tokio::time::sleep(limit) => {}
    }
    own.cancel();
    work.await
}
tokio::task_local! { static CAP: Instant; }
/// Run `future` with the turns inside it held to `cap` in total: no limit
/// started in there, a retry's included, reaches past that moment.
///
/// For work that holds other work up while nobody is there to answer it:
/// outside [`run`] there is no card, so a turn that gets stuck on a question
/// ends only when its limit does.
pub(crate) async fn capped<F: std::future::Future>(cap: Duration, future: F) -> F::Output {
    CAP.scope(Instant::now() + cap, future).await
}
pub fn current() -> Option<Arc<Control>> {
    CURRENT.try_with(Arc::clone).ok()
}
pub fn check(agent: &str) -> Result<(), crate::bot::dispatcher::DispatchError> {
    if current().is_some_and(|c| {
        let s = c.state.lock().unwrap();
        s.cancelled || s.timed_out
    }) {
        Err(stop_error(agent))
    } else {
        Ok(())
    }
}
pub fn stop_error(agent: &str) -> crate::bot::dispatcher::DispatchError {
    if current().is_some_and(|c| c.cancelled()) {
        crate::bot::dispatcher::DispatchError::Cancelled(agent.into())
    } else {
        crate::bot::dispatcher::DispatchError::Timeout(agent.into())
    }
}
pub struct Budget {
    pub control: Option<Arc<Control>>,
    deadline: Instant,
}
impl Budget {
    pub fn new(limit: Duration) -> Self {
        Self::with_control(limit, current())
    }
    pub fn with_control(limit: Duration, control: Option<Arc<Control>>) -> Self {
        let limit = CAP
            .try_with(|end| limit.min(end.saturating_duration_since(Instant::now())))
            .unwrap_or(limit);
        if let Some(c) = &control {
            let mut state = c.state.lock().unwrap();
            // Sequential model calls get their own vendor timeout. Concurrent
            // calls share the active lease and the same stop button.
            if state.budgets == 0 {
                state.policy = Some(Policy::new(Instant::now(), limit));
                if state.terminal_notice && !state.cancelled {
                    state.terminal_notice = false;
                    state.notice += 1;
                    state.message = "已開始後續處理，仍可隨時中斷。".into();
                }
            }
            state.budgets += 1;
        }
        Self {
            control,
            deadline: Instant::now() + limit,
        }
    }
    pub fn activity(&self) {
        if let Some(c) = &self.control {
            c.activity();
        }
    }
    pub fn background(&self, running: bool) {
        if let Some(c) = &self.control {
            c.background(running);
        }
    }
    pub async fn stopped(&self) {
        loop {
            if let Some(c) = &self.control {
                if c.tick(Instant::now()) == Decision::Stop {
                    return;
                }
                tokio::select! { _ = c.wake.notified() => {}, _ = tokio::time::sleep(Duration::from_millis(100)) => {} }
            } else {
                tokio::time::sleep_until(self.deadline).await;
                return;
            }
        }
    }
}
impl Drop for Budget {
    fn drop(&mut self) {
        if let Some(c) = &self.control {
            let mut state = c.state.lock().unwrap();
            state.budgets = state.budgets.saturating_sub(1);
            if state.budgets == 0 {
                // A failed subcall may legitimately fall back to a summary or
                // proceed after optional compaction. User cancellation alone
                // is sticky across the whole turn.
                state.timed_out = false;
                state.policy = None;
            }
        }
    }
}

struct Entry {
    chat: i64,
    thread: Option<i32>,
    requester: Option<i64>,
    control: Arc<Control>,
}
fn entries() -> &'static Mutex<HashMap<String, Entry>> {
    static STORE: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();
    STORE.get_or_init(Mutex::default)
}
struct Registration {
    id: String,
}
impl Registration {
    fn new(chat: i64, thread: Option<i32>, requester: Option<i64>, control: Arc<Control>) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // Process start salt prevents an old button targeting a turn after restart.
        static SALT: OnceLock<u128> = OnceLock::new();
        let salt = SALT.get_or_init(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        });
        let id = format!("{salt:x}-{:x}", NEXT.fetch_add(1, Ordering::Relaxed));
        entries().lock().unwrap().insert(
            id.clone(),
            Entry {
                chat,
                thread,
                requester,
                control,
            },
        );
        Self { id }
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        entries().lock().unwrap().remove(&self.id);
    }
}
pub fn operate(
    id: &str,
    chat: i64,
    thread: Option<i32>,
    user: i64,
    owner: bool,
    resume: bool,
) -> bool {
    let all = entries().lock().unwrap();
    let Some(e) = all.get(id) else {
        return false;
    };
    if e.chat != chat || e.thread != thread || (!owner && e.requester != Some(user)) {
        return false;
    }
    if resume {
        return e.control.resume();
    } else {
        e.control.cancel();
    }
    true
}
async fn await_card_retry(error: crate::bot::action_cards::DeliveryError) {
    match error {
        crate::bot::action_cards::DeliveryError::Permanent => std::future::pending::<()>().await,
        crate::bot::action_cards::DeliveryError::RetryAfter(delay) => tokio::time::sleep(delay).await,
    }
}

/// Run a foreground or scheduled turn with a durable Telegram control card.
/// The callback handler runs independently of the busy per-agent lane.
/// Dropping this future retires the registry entry; stale buttons cannot hit
/// another turn. Telegram failure never changes execution/cancellation state.
pub async fn run<F: std::future::Future>(
    bot: &crate::bot::outbound::Tg,
    chat: i64,
    thread: Option<i32>,
    requester: Option<i64>,
    future: F,
) -> F::Output {
    use teloxide::{
        types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup},
    };
    let control = Control::new();
    let registration = Registration::new(chat, thread, requester, control.clone());
    let keyboard = |both: bool| {
        let mut row = Vec::new();
        if both {
            row.push(InlineKeyboardButton::callback(
                "繼續 10 分鐘",
                format!("turn:go:{}", registration.id),
            ));
        }
        row.push(InlineKeyboardButton::callback(
            "⏹ 中斷本輪",
            format!("turn:stop:{}", registration.id),
        ));
        InlineKeyboardMarkup::new(vec![row])
    };
    let cards = crate::bot::action_cards::ActionCards::default();
    let send = |text: String, buttons: Option<bool>, silent: bool| {
        let markup = buttons.map(&keyboard).unwrap_or_else(|| InlineKeyboardMarkup::new(Vec::<Vec<InlineKeyboardButton>>::new()));
        cards.send_checked(bot, chat, thread, text, markup, silent)
    };
    let first = send(
        "正在處理這一輪。可隨時按中斷；已完成的操作不會自動復原。".into(),
        Some(false), true,
    ).await;
    let mut refresh = crate::bot::prompt_refresh::PromptRefresh::new(std::time::Instant::now());
    let first_error=match first {
        Ok(_) => { refresh.sent(0, std::time::Instant::now()); None }
        Err(error) => { refresh.failed(std::time::Instant::now()); Some(error) }
    };
    let output = {
        let ui = async {
            if let Some(error)=first_error { await_card_retry(error).await; }
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let card = control.card_view();
                if refresh.due(card.version, card.waiting, std::time::Instant::now()) {
                    match send(card.message, card.buttons, card.silent).await {
                      Ok(m) => {
                        refresh.sent(card.version, std::time::Instant::now());
                        tracing::info!(target: "kage::turn_control", chat, ?thread,
                            message_id=m.0, version=card.version, waiting=card.waiting, "control card sent at latest position");
                        cards.remove_except(bot, chat, Some(m)).await;
                      }
                      Err(error) => {
                        refresh.failed(std::time::Instant::now());
                        tracing::warn!(target: "kage::turn_control", chat, ?thread, version=card.version, ?error,
                            "control card delivery failed; respecting Telegram retry policy");
                        await_card_retry(error).await;
                      }
                    }
                }
            }
        };
        tokio::pin!(ui);
        tokio::select! { result = CURRENT.scope(control.clone(), future) => result, _ = &mut ui => unreachable!() }
    };
    drop(registration);
    let keep = if control.card_view().preserve { cards.latest() } else { None };
    // Delete unconfirmed activations too; their IDs were recorded before enabling buttons.
    cards.remove_except(bot, chat, keep).await;
    if let Some(id) = keep {
        use teloxide::payloads::EditMessageTextSetters;
        let _ = tokio::time::timeout(Duration::from_secs(5),
            bot.edit(ChatId(chat), id, "本輪操作按鈕已失效；處理結果請看接續訊息。")
                .reply_markup(InlineKeyboardMarkup::new(Vec::<Vec<InlineKeyboardButton>>::new()))
        ).await;
    }
    output
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    /// Is a button holding this turn's clock? For tests of the code that asks.
    /// (Kept down here: an inline test-only item above would cut the source
    /// guards that read this file up to the first test attribute.)
    pub(crate) fn waiting_on_a_person(control: &Control) -> bool {
        control.state.lock().unwrap().holds > 0
    }
    /// How long a turn started right here with `limit` would really get. For
    /// tests of code that starts turns without waiting one out.
    pub(crate) fn limit_in_force(limit: Duration) -> Duration {
        Budget::new(limit).deadline.saturating_duration_since(Instant::now())
    }
    #[test]
    fn a_turn_runs_three_hours_before_anyone_is_asked() {
        let start=Instant::now();let mut p=Policy::new(start,TURN_LIMIT);
        assert_eq!(p.tick(start+Duration::from_secs(10_799)),Decision::Wait);
        assert_eq!(p.tick(start+Duration::from_secs(10_800)),Decision::Ask);
    }
    #[tokio::test(start_paused = true)]
    async fn a_cap_covers_everything_inside_it_and_nothing_else() {
        let near=|got:Duration,want:Duration|got<=want&&got+Duration::from_secs(5)>want;
        let cap=Duration::from_secs(600);
        capped(cap,async{
            assert!(near(limit_in_force(TURN_LIMIT),cap));
            assert!(near(limit_in_force(cap/2),cap/2),"a cap never lengthens");
            // A retry starts a limit of its own; it only gets what is left.
            tokio::time::sleep(Duration::from_secs(400)).await;
            let left=limit_in_force(TURN_LIMIT);
            assert!(near(left,Duration::from_secs(200)),"{left:?}");
            // A turn with a card is held to it as well.
            let c=Control::new();
            let _budget=Budget::with_control(TURN_LIMIT,Some(c.clone()));
            let left=c.state.lock().unwrap().policy.as_ref().unwrap().deadline-Instant::now();
            assert!(near(left,Duration::from_secs(200)),"{left:?}");
        }).await;
        assert!(near(limit_in_force(TURN_LIMIT),TURN_LIMIT),"gone once the capped work is done");
    }
    /// The limit a job asked for replaces the dispatcher's own in both
    /// directions, for whatever asks for it and for nothing else.
    #[tokio::test]
    async fn a_jobs_limit_replaces_the_dispatchers_own_and_leaves_short_calls_alone() {
        let hours=|n:u64|Duration::from_secs(n*3600);
        with_limit(hours(12),async{
            assert_eq!(limit_or(TURN_LIMIT),hours(12),"longer");
            assert_eq!(with_limit(hours(1),async{limit_or(TURN_LIMIT)}).await,hours(1),"shorter");
            // A call that brings its own few seconds and is not a turn.
            let short=Duration::from_secs(30);
            assert!(limit_in_force(short)<=short,"a short call was stretched to the job's limit");
        }).await;
        assert_eq!(limit_or(TURN_LIMIT),TURN_LIMIT,"gone once the job is done");
    }
    /// Typesetting a piece of a report starts while the turn that wrote it is
    /// still running, for twelve hours if its job said so. The side job's hour
    /// is its own and ends on time however busy it is, and the turn's ⏹ still
    /// stops it.
    #[tokio::test(start_paused = true)]
    async fn a_side_job_has_its_own_clock_and_the_turns_stop_button() {
        let hour=Duration::from_secs(3600);
        let side=||beside(hour,async{
            let budget=Budget::new(limit_or(TURN_LIMIT));
            let busy=async{loop{budget.activity();tokio::time::sleep(Duration::from_secs(30)).await;}};
            tokio::select!{_=budget.stopped()=>{},_=busy=>{}}
        });
        let turn=Control::new();
        CURRENT.scope(turn.clone(),async{
            let _running=Budget::new(hour*12);
            let began=Instant::now();
            side().await;
            let took=began.elapsed();
            assert!(took>=hour && took<hour+Duration::from_secs(5),"went on for {took:?}");
            let began=Instant::now();
            tokio::join!(side(),async{tokio::time::sleep(Duration::from_secs(5)).await;turn.cancel();});
            assert!(began.elapsed()<Duration::from_secs(10),"⏹ did not reach it: {:?}",began.elapsed());
        }).await;
        let began=Instant::now();
        side().await;
        assert_eq!(began.elapsed().as_secs(),3600,"with no turn around it: its hour, and no more");
    }
    /// Nightly work holds every lane; no job's limit gets past its cap.
    #[tokio::test]
    async fn a_jobs_limit_does_not_reach_past_a_cap() {
        let (hour,long)=(Duration::from_secs(3600),Duration::from_secs(12*3600));
        let inside=capped(hour,with_limit(long,async{limit_in_force(limit_or(TURN_LIMIT))})).await;
        let around=with_limit(long,capped(hour,async{limit_in_force(limit_or(TURN_LIMIT))})).await;
        assert!(inside<=hour && around<=hour,"{inside:?} {around:?}");
    }
    #[test]
    fn a_turn_waiting_on_a_person_is_not_stopped_by_its_time_limit() {
        let c=Control::new();
        let _budget=Budget::with_control(Duration::from_secs(1),Some(c.clone()));
        let now=Instant::now();
        let hold=c.hold();
        for after in [2,3600,12*3600] {
            assert_eq!(c.tick(now+Duration::from_secs(after)),Decision::Wait,"stopped or asked after {after}s of waiting on a person");
        }
        assert_eq!(c.card_view().version,0,"waiting on a person must not raise a time-limit notice");
        drop(hold);
        // Answered: at least EXTENSION from the answer, then the usual rules.
        let answered=Instant::now();
        assert_eq!(c.tick(answered+EXTENSION-Duration::from_secs(1)),Decision::Wait);
        assert_eq!(c.tick(answered+EXTENSION+Duration::from_secs(1)),Decision::Ask);
    }

    #[test]
    fn the_stop_button_still_works_while_waiting_on_a_person() {
        let c=Control::new();
        let _budget=Budget::with_control(Duration::from_secs(3600),Some(c.clone()));
        let _hold=c.hold();
        assert_eq!(c.tick(Instant::now()),Decision::Wait);
        c.cancel();
        assert_eq!(c.tick(Instant::now()),Decision::Stop);
    }

    #[test]
    fn the_clock_stays_stopped_until_the_last_button_is_answered() {
        let c=Control::new();
        let _budget=Budget::with_control(Duration::from_secs(1),Some(c.clone()));
        let late=Instant::now()+Duration::from_secs(7200);
        let (first,second)=(c.hold(),c.hold());
        drop(first);
        assert_eq!(c.tick(late),Decision::Wait,"one button answered, another still on screen");
        drop(second);
        assert_eq!(c.tick(late),Decision::Ask);
    }

    #[test]
    fn a_pending_one_minute_warning_is_withdrawn_when_a_person_is_asked() {
        let c=Control::new();
        let _budget=Budget::with_control(Duration::from_secs(1),Some(c.clone()));
        let now=Instant::now();
        assert_eq!(c.tick(now+Duration::from_secs(2)),Decision::Ask);
        assert!(c.card_view().waiting);
        let warned=c.card_view().version;
        let _hold=c.hold();
        let card=c.card_view();
        assert!(!card.waiting,"the card still says it will stop within a minute");
        // A version that went back to 0 reads as "no notice" in card_view:
        // the buttons go away and the card is no longer kept.
        assert!(card.version>warned,"the new wording must be a newer notice: {} after {warned}",card.version);
        assert_eq!(card.buttons,Some(true),"the stop button must stay on the card while a person is asked");
        assert!(card.preserve && !card.silent);
        assert!(card.message.contains("不計入時限"),"{}",card.message);
        assert_eq!(c.tick(now+Duration::from_secs(600)),Decision::Wait);
    }

    #[tokio::test]
    async fn until_cancelled_resolves_only_on_the_stop_button() {
        let c=Control::new();
        assert!(tokio::time::timeout(Duration::from_millis(250),c.until_cancelled()).await.is_err());
        let waiter={let c=c.clone();tokio::spawn(async move {c.until_cancelled().await})};
        c.cancel();
        tokio::time::timeout(Duration::from_secs(2),waiter).await.unwrap().unwrap();
    }

    #[test]
    fn each_continue_press_stacks_ten_minutes_and_shows_the_taipei_end_time() {
        use chrono::TimeZone;
        let now=Instant::now();
        // 08:29:30 UTC = 16:29:30 Taipei; 10 min left + one press -> ends 16:49.
        let wall=chrono::Utc.with_ymd_and_hms(2026,11,30,8,29,30).unwrap();
        let c=Control::new();c.arm(Duration::from_secs(600));
        {let mut s=c.state.lock().unwrap();s.policy.as_mut().unwrap().deadline=now+Duration::from_secs(600);}
        let dl=|c:&Control|c.state.lock().unwrap().policy.as_ref().unwrap().deadline;
        let v0=c.card_view().version;
        assert!(c.press_at(now,wall));
        let (m1,v1)={let v=c.card_view();(v.message,v.version)};
        assert_eq!(dl(&c),now+Duration::from_secs(1200));
        assert!(c.press_at(now,wall));
        let (m2,v2)={let v=c.card_view();(v.message,v.version)};
        assert!(v1>v0 && v2>v1,"each press must publish a newer card: {v0} {v1} {v2}");
        assert_eq!(dl(&c),now+Duration::from_secs(1800),"two presses add 20 minutes");
        assert_ne!(m1,m2);
        assert!(m1.contains("16:49"),"{m1}");
        assert!(m2.contains("16:59"),"{m2}");
        assert!(m2.contains("多 10 分鐘"));
    }
    #[test]
    fn pressing_after_the_deadline_gives_ten_minutes_from_now_and_auto_extension_does_not_stack() {
        let now=Instant::now();
        let mut p=Policy::new(now,Duration::from_secs(100));
        p.press(now+Duration::from_secs(500));
        assert_eq!(p.deadline,now+Duration::from_secs(1100));
        // Activity-driven extension keeps max semantics: two in a row do not add 20 minutes.
        let mut p=Policy::new(now,Duration::from_secs(100));
        p.activity(now+Duration::from_secs(100));
        assert_eq!(p.tick(now+Duration::from_secs(100)),Decision::Extended);
        let d=p.deadline;
        p.resume(now+Duration::from_secs(100));
        assert_eq!(p.deadline,d,"auto extension is max, not additive");
        assert_eq!(d,now+Duration::from_secs(700));
    }
    #[test]
    fn the_continue_button_callback_uses_the_stacking_path() {
        let src=include_str!("turn_control.rs").split("#[cfg(test)]").next().unwrap()
            .lines().filter(|l|!l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        let body=src.split("    fn resume(&self) -> bool {").nth(1).unwrap().split("fn press_at(").next().unwrap();
        assert!(body.contains(&["self.press", "_at("].concat()));
        let press=src.split("fn press_at(").nth(1).unwrap().split("self.wake.notify_waiters").next().unwrap();
        assert!(press.contains(&["p.press", "(now)"].concat()));
        assert!(!press.contains(&["p.resume", "("].concat()),"button must not use the max-only path");
        let op=src.split("pub fn operate(").nth(1).unwrap().split("e.control.cancel").next().unwrap();
        assert!(op.contains(&["e.control.", "resume()"].concat()));
        // The continue button must send the "go" payload ...
        let label=src.split(&["\"繼續 10 ", "分鐘\","].concat()).nth(1).unwrap().split(')').next().unwrap();
        assert!(label.contains(&["\"turn:", "go:{}\""].concat()),"continue button payload: {label}");
        // ... and the callback handler must map "go" (and only "go") to resume.
        let runner=include_str!("teloxide_runner.rs").split("#[cfg(test)]").next().unwrap()
            .lines().filter(|l|!l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        let cb=runner.split(&["strip_prefix(\"", "turn:\")"].concat()).nth(1).unwrap().split("answer_callback_query").next().unwrap();
        assert!(cb.contains(&["matches!(action, \"go\"", " | \"stop\")"].concat()),"the handler must accept the go payload: {cb}");
        let call=cb.split(&["turn_control::", "operate("].concat()).nth(1).unwrap().split("});").next().unwrap();
        let flag=call.rsplit(',').next().unwrap().trim().strip_suffix(')').unwrap_or("").trim();
        assert_eq!(flag,["action == ", "\"go\""].concat(),"resume flag must be exactly action == go: {call}");
    }

    #[test]
    fn continuing_cannot_shorten_a_fresh_followup_deadline() {
        let now=Instant::now();let mut p=Policy::new(now,Duration::from_secs(3600));
        let original=p.deadline;p.resume(now+Duration::from_secs(1));
        assert!(p.deadline>=original);
        assert!(!p.grace);
    }
    async fn card_delivery_case(rate_limited: bool) {
        use crate::bot::action_cards::tests::{request,respond};
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot=crate::bot::outbound::Tg::new(teloxide::Bot::new("123:test").set_api_url(format!("http://{}",listener.local_addr().unwrap()).parse().unwrap()));
        let server=tokio::spawn(async move {
            let (s,_)=request(&listener).await;
            let start=Instant::now();
            if rate_limited {respond(s,r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":8}}"#).await;}
            else {respond(s,r#"{"ok":false,"error_code":400,"description":"Bad Request: TOPIC_CLOSED"}"#).await;}
            assert!(tokio::time::timeout(Duration::from_millis(6500),listener.accept()).await.is_err(),"must not retry a permanent error or precede retry-after");
            if rate_limited {
                let message=r#"{"ok":true,"result":{"message_id":41,"date":1,"chat":{"id":-123,"type":"supergroup","title":"test"},"text":"card"}}"#;
                let (s,_)=request(&listener).await;assert!(start.elapsed()>=Duration::from_secs(8));respond(s,message).await;
                let (s,body)=request(&listener).await;assert_eq!(body["message_id"],41);respond(s,message).await;
                let (s,body)=request(&listener).await;assert_eq!(body["message_id"],41);respond(s,r#"{"ok":true,"result":true}"#).await;
            }
        });
        run(&bot,-123,Some(2),Some(7),tokio::time::sleep(Duration::from_secs(if rate_limited {11}else{7}))).await;
        tokio::time::timeout(Duration::from_secs(3),server).await.unwrap().unwrap();
    }
    #[tokio::test]
    async fn permanent_control_card_errors_stop_retrying() { card_delivery_case(false).await; }
    #[tokio::test]
    async fn control_card_retry_respects_telegram_retry_after() { card_delivery_case(true).await; }

    #[test]
    fn running_subagents_keep_a_silent_turn_from_being_asked_or_stopped() {
        let c=Control::new();
        let budget=Budget::with_control(Duration::from_secs(1),Some(c.clone()));
        let now=Instant::now();
        budget.background(true);
        // No stdout at all, well past the limit: extended, never Ask/Stop.
        assert_eq!(c.tick(now+Duration::from_secs(2)),Decision::Extended);
        assert_eq!(c.tick(now+Duration::from_secs(700)),Decision::Extended);
        assert!(c.card_view().message.contains("子代理"));
        // Subagents done: the ordinary idle rule applies again.
        budget.background(false);
        assert_eq!(c.tick(now+Duration::from_secs(1400)),Decision::Ask);
        assert_eq!(c.tick(now+Duration::from_secs(1470)),Decision::Stop);
    }
    #[test]
    fn running_subagents_stop_counting_after_the_ceiling() {
        let c=Control::new();
        let budget=Budget::with_control(Duration::from_secs(1),Some(c.clone()));
        let now=Instant::now();
        budget.background(true);
        assert_eq!(c.tick(now+Duration::from_secs(4*3600-60)),Decision::Extended);
        assert_eq!(c.tick(now+Duration::from_secs(4*3600+700)),Decision::Ask);
    }
    /// A job may give its turn longer than subagents are usually trusted for.
    /// One that has been at it all along still counts when that limit comes
    /// up, and still not forever.
    #[test]
    fn subagents_count_past_the_end_of_a_long_limit() {
        let c=Control::new();
        let budget=Budget::with_control(Duration::from_secs(6*3600),Some(c.clone()));
        let now=Instant::now();
        budget.background(true);
        assert_eq!(c.tick(now+Duration::from_secs(6*3600+1)),Decision::Extended,"six hours in, the subagent is still working");
        assert_eq!(c.tick(now+Duration::from_secs(7*3600+700)),Decision::Ask);
        assert_eq!(background_ceiling(TURN_LIMIT),Duration::from_secs(4*3600),"a conversation keeps the four hours it had");
    }
    #[test]
    fn the_stop_button_still_wins_over_running_subagents() {
        let c=Control::new();
        let budget=Budget::with_control(Duration::from_secs(1),Some(c.clone()));
        budget.background(true);
        c.cancel();
        assert_eq!(c.tick(Instant::now()+Duration::from_secs(2)),Decision::Stop);
    }
    #[test]
    fn expired_notice_does_not_reactivate_when_its_budget_is_dropped() {
        let c=Control::new();
        let budget=Budget::with_control(Duration::from_secs(1),Some(c.clone()));
        let now=Instant::now();
        assert_eq!(c.tick(now+Duration::from_secs(2)),Decision::Ask);
        assert_eq!(c.tick(now+Duration::from_secs(63)),Decision::Stop);
        drop(budget);
        assert_eq!(c.card_view().buttons,None);
        assert!(c.card_view().silent);
        let notice=c.card_view().version;
        c.resume();
        assert_eq!(c.card_view().version,notice,"expired resume must not claim extension");
        let _next=Budget::with_control(Duration::from_secs(5),Some(c.clone()));
        assert_eq!(c.card_view().buttons,Some(true));
        assert_ne!(c.card_view().version,notice);
    }

    #[test]
    fn card_view_only_offers_live_choices_and_preserves_notices() {
        let c=Control::new();c.arm(Duration::from_secs(300));
        let v=c.card_view();assert_eq!(v.buttons,Some(false));assert!(!v.waiting);assert!(v.silent);assert!(!v.preserve);
        { let mut s=c.state.lock().unwrap();s.notice=1;s.policy.as_mut().unwrap().grace=true; }
        let v=c.card_view();assert_eq!(v.buttons,Some(true));assert!(v.waiting);assert!(!v.silent);assert!(v.preserve);
        { c.state.lock().unwrap().policy.as_mut().unwrap().grace=false; }
        assert!(!c.card_view().waiting);
        for cancelled in [true,false] {
            {let mut s=c.state.lock().unwrap();s.cancelled=cancelled;s.timed_out=!cancelled;}
            let v=c.card_view();assert_eq!(v.buttons,None);assert!(!v.waiting);assert!(v.silent);assert!(v.preserve);
        }
    }
    #[test]
    fn recent_work_extends_but_a_live_process_alone_does_not() {
        let start = Instant::now();
        let mut p = Policy::new(start, Duration::from_secs(100));
        p.activity(start + Duration::from_secs(99));
        assert_eq!(p.tick(start + Duration::from_secs(100)), Decision::Extended);
        assert_eq!(p.tick(start + Duration::from_secs(101)), Decision::Wait);
        assert_eq!(p.tick(start + Duration::from_secs(700)), Decision::Ask);
        assert_eq!(p.tick(start + Duration::from_secs(759)), Decision::Wait);
        assert_eq!(p.tick(start + Duration::from_secs(760)), Decision::Stop);
    }
    #[test]
    fn idle_gets_grace_and_continue_is_a_bounded_lease() {
        let start = Instant::now();
        let mut p = Policy::new(start, Duration::from_secs(300));
        assert_eq!(p.tick(start + Duration::from_secs(300)), Decision::Ask);
        p.resume(start + Duration::from_secs(330));
        assert_eq!(p.tick(start + Duration::from_secs(360)), Decision::Wait);
        assert_eq!(p.tick(start + Duration::from_secs(930)), Decision::Ask);
        assert_eq!(p.tick(start + Duration::from_secs(990)), Decision::Stop);
    }
    #[test]
    fn cancel_wins_and_cannot_be_undone() {
        let start = Instant::now();
        let c = Control::new();
        c.arm(Duration::from_secs(300));
        c.cancel();
        c.resume();
        c.activity();
        assert_eq!(c.tick(start + Duration::from_secs(1)), Decision::Stop);
        assert!(c.cancelled());
    }
    #[test]
    fn buttons_are_scoped_authorized_and_expire_without_touching_a_new_turn() {
        let c = Control::new();
        let guard = Registration::new(-123, Some(2), Some(7), c.clone());
        let id = guard.id.clone();
        assert!(!operate(&id, -123, Some(3), 7, false, false));
        assert!(!operate(&id, -123, Some(2), 8, false, false));
        assert!(!operate(&id, -124, Some(2), 7, true, false));
        assert!(operate(&id, -123, Some(2), 7, false, false));
        assert!(c.cancelled());
        drop(guard);
        let next = Control::new();
        let _next_guard = Registration::new(-123, Some(2), Some(7), next.clone());
        assert!(!operate(&id, -123, Some(2), 7, true, false));
        assert!(!next.cancelled());
    }
    #[test]
    fn owner_can_control_a_scheduled_turn_but_other_users_cannot() {
        let c = Control::new();
        let g = Registration::new(-123, Some(2), None, c.clone());
        assert!(!operate(&g.id, -123, Some(2), 7, false, false));
        assert!(operate(&g.id, -123, Some(2), 7, true, false));
        assert!(c.cancelled());
    }
    #[tokio::test]
    async fn controls_are_task_local_and_shutdown_is_observed_promptly() {
        let c = Control::new();
        CURRENT
            .scope(c.clone(), async {
                assert!(current().is_some());
                let budget = Budget::new(Duration::from_secs(3600));
                c.cancel();
                tokio::time::timeout(Duration::from_millis(200), budget.stopped())
                    .await
                    .unwrap();
            })
            .await;
        assert!(current().is_none());
    }
    #[tokio::test]
    async fn stop_button_kills_the_cli_and_a_tool_in_another_session() {
        use std::process::Stdio;
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("tool.pid");
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg("setsid sh -c 'echo $$ > \"$1\"; sleep 90' tool \"$1\" & wait")
            .arg("cli")
            .arg(&pid_file)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = command.spawn().unwrap();
        let cli = child.id().unwrap();
        let c = Control::new();
        let cancel = c.clone();
        let waiter = tokio::spawn(CURRENT.scope(c, async move {
            crate::bot::proc_tree::wait_or_kill_tree(
                child,
                Duration::from_secs(3600),
                "probe",
                None,
                crate::bot::vendor::BatchActivity::Stdout,
            )
            .await
        }));
        tokio::time::timeout(Duration::from_secs(3), async {
            while !pid_file.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let tool: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(3), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_err());
        for pid in [cli, tool] {
            let running = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .is_some_and(|s| {
                    s[s.rfind(')').unwrap() + 1..]
                        .trim_start()
                        .chars()
                        .next()
                        .is_some_and(|v| v != 'Z')
                });
            assert!(!running, "process {pid} survived cancellation");
        }
    }

    #[test]
    fn all_provider_and_entrypoint_control_wiring_is_present() {
        use crate::bot::vendor::{TurnControlSupport, Vendor};
        fn production(src: &str) -> String {
            src.split("#[cfg(test)]")
                .next()
                .unwrap()
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
        }
        for kind in crate::config::DispatcherKind::ALL {
            let src = match kind {
                crate::config::DispatcherKind::Claude => include_str!("claude_cli_dispatcher.rs"),
                crate::config::DispatcherKind::Codex => include_str!("codex_cli_dispatcher.rs"),
                crate::config::DispatcherKind::CodexAppServer => {
                    include_str!("codex_app_server.rs")
                }
                crate::config::DispatcherKind::Gemini => include_str!("gemini_cli_dispatcher.rs"),
            };
            match Vendor::batch_activity(*kind) {
                crate::bot::vendor::BatchActivity::NotApplicable(why)=>assert!(!why.is_empty()),
                _=>assert!(production(src).contains(&format!("{}crate::config::DispatcherKind::{kind:?})", ["Vendor::", "batch_activity("].concat()))),
            }
            match Vendor::turn_control(*kind) {
                TurnControlSupport::Supported { calls } => {
                    assert!(!calls.is_empty());
                    for call in calls {
                        assert!(production(src).contains(call), "{kind:?}: {call} missing");
                    }
                }
                TurnControlSupport::NotApplicable(why) => assert!(!why.trim().is_empty()),
            }
        }
        let native = production(include_str!("codex_app_server.rs"));
        for entry in ["compact", "start_input"] {
            let body = native.split(&format!("async fn {entry}(" )).nth(1).unwrap()
                .split("\n    async fn ").next().unwrap();
            assert!(body.contains(&["control: crate::bot::turn_control::", "current()"].concat()), "{entry}: missing activity control");
        }
        for entry in ["dispatch_ephemeral", "dispatch_streaming"] {
            let body=native.split(&format!("async fn {entry}(")).nth(1).unwrap()
                .split("\n    async fn ").next().unwrap();
            assert!(body.contains(&["self.", "start_input("].concat()), "{entry}: missing shared activity/control starter");
        }
        let route = native.split("async fn route_notification(").nth(1).unwrap()
            .split("async fn send_request(").next().unwrap();
        assert!(route.contains(&["if let Some(c) = &state.control { ", "c.activity();"].concat()));
        let pipes = production(include_str!("proc_tree.rs"));
        assert!(pipes.contains(&["if progress.feed(", "&chunk[..n])"].concat()));
        assert!(pipes.contains(&["if let Some(c) = &out_control { ", "c.activity();"].concat()));
        assert!(pipes.contains(&["let out_control = ", "budget.control.clone();"].concat()));
        let err=pipes.split("let mut err_task =").nth(1).unwrap().split("let finished =").next().unwrap();
        assert!(!err.contains(&[".activity", "()"].concat()), "stderr diagnostics must not extend the timeout");
        let runner = production(include_str!("teloxide_runner.rs"));
        let run = ["turn_control", "::run("].concat();
        assert_eq!(runner.matches(&run).count(), 2, "ordinary and sessionless entry points both need controls");
        assert!(runner.contains(&["msg.thread_id, ", "inbound.user_id,"].concat()), "the carrier bot must not replace the actual requester");
        assert!(runner.contains(&["thread_id, ", "inbound.user_id, async"].concat()));
        assert!(production(include_str!("../cron/scheduler.rs")).contains(&run));
        let callback = runner
            .split("async fn handle_callback_query(")
            .nth(1)
            .unwrap();
        let gate = callback.find("is_registered_user").unwrap();
        let operate = callback
            .find(&["turn_control", "::operate("].concat())
            .unwrap();
        assert!(
            gate < operate,
            "control callback bypasses registration gate"
        );
        let endpoint = runner
            .split("async fn handle_callback_update(")
            .nth(1)
            .unwrap()
            .split("async fn handle_edited")
            .next()
            .unwrap();
        assert!(
            endpoint.contains(&["tokio", "::spawn("].concat()),
            "busy chat blocks stop clicks"
        );
        let tree = production(include_str!("proc_tree.rs"));
        assert!(tree.contains(&["watch_process", "(pid, pipes, &budget)"].concat()));
        assert!(tree.contains(&["budget", ".stopped()"].concat()));
    }
    #[tokio::test]
    async fn continue_clicks_extend_only_live_turns_and_stopped_checks_fail() {
        let c=Control::new(); c.arm(Duration::from_secs(1));
        let g=Registration::new(-900,Some(7),Some(10),c.clone());
        assert!(operate(&g.id,-900,Some(7),10,false,true));
        assert_eq!(c.tick(Instant::now()+Duration::from_secs(2)),Decision::Wait);
        c.cancel();
        assert!(!operate(&g.id,-900,Some(7),10,false,true));
        CURRENT.scope(c,async { assert!(matches!(check("probe"),Err(crate::bot::dispatcher::DispatchError::Cancelled(_)))); }).await;
        let c=Control::new();c.arm(Duration::ZERO);
        assert_eq!(c.tick(Instant::now()),Decision::Ask);
        assert_eq!(c.tick(Instant::now()+GRACE),Decision::Stop);
        let g=Registration::new(-900,Some(7),Some(10),c.clone());
        assert!(!operate(&g.id,-900,Some(7),10,false,true));
        CURRENT.scope(c,async { assert!(matches!(check("probe"),Err(crate::bot::dispatcher::DispatchError::Timeout(_)))); }).await;
    }

    #[test]
    fn sequential_dispatches_start_a_fresh_vendor_budget() {
        let c = Control::new();
        let first = Budget::with_control(Duration::from_secs(1), Some(c.clone()));
        let original = c.state.lock().unwrap().policy.as_ref().unwrap().deadline;
        let concurrent = Budget::with_control(Duration::from_secs(3600), Some(c.clone()));
        assert_eq!(c.state.lock().unwrap().policy.as_ref().unwrap().deadline, original);
        drop(concurrent); drop(first);
        let _second = Budget::with_control(Duration::from_secs(3600), Some(c.clone()));
        assert!(c.state.lock().unwrap().policy.as_ref().unwrap().deadline > original + Duration::from_secs(3500));
    }

    #[tokio::test]
    async fn timeout_of_a_finished_subcall_does_not_disable_fallback_but_cancel_does() {
        let c=Control::new();
        CURRENT.scope(c.clone(), async {
            let first=Budget::new(Duration::ZERO);
            let concurrent=Budget::new(Duration::from_secs(50));
            assert_eq!(c.tick(Instant::now()),Decision::Ask);
            assert_eq!(c.tick(Instant::now()+GRACE),Decision::Stop);
            drop(first);
            assert!(check("summary").is_err(), "concurrent call still stopping");
            drop(concurrent);
            assert!(check("summary").is_ok(), "finished timeout must allow the summary fallback");
            let next=Budget::new(Duration::from_secs(100));
            assert_eq!(c.tick(Instant::now()),Decision::Wait);
            c.cancel();drop(next);
            assert!(matches!(check("summary"),Err(crate::bot::dispatcher::DispatchError::Cancelled(_))));
        }).await;
    }

    #[tokio::test]
    async fn retry_output_and_stderr_are_not_model_activity() {
        use std::sync::atomic::{AtomicUsize,Ordering};
        use crate::bot::partial_output::Pipe;
        let c=Control::new();let worker=c.clone();
        let seen=Arc::new(AtomicUsize::new(0));let observed=seen.clone();
        let tee:crate::bot::partial_output::Tee=Arc::new(move |pipe,_| {
            observed.fetch_or(match pipe { Pipe::Out=>1,Pipe::Err=>2 },Ordering::SeqCst);
        });
        let mut cmd=tokio::process::Command::new("sh");
        cmd.args(["-c", "printf '%s\\n' '{\"type\":\"system\",\"subtype\":\"api_retry\"}'; printf '%s\\n' 'reconnecting' >&2; exec sleep 90"])
            .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
        let task=tokio::spawn(CURRENT.scope(worker,async move {
            crate::bot::proc_tree::wait_or_kill_tree(cmd.spawn().unwrap(),Duration::from_secs(3600),"probe",Some(tee),crate::bot::vendor::Vendor::batch_activity(crate::config::DispatcherKind::Claude)).await
        }));
        tokio::time::timeout(Duration::from_secs(3),async {
            while seen.load(Ordering::SeqCst)!=3 { tokio::time::sleep(Duration::from_millis(5)).await; }
        }).await.unwrap();
        let activity=c.state.lock().unwrap().policy.as_ref().unwrap().last_activity;
        c.cancel();assert!(task.await.unwrap().is_err());
        assert!(activity.is_none(), "retry and diagnostic bytes are not evidence of work");
    }

    #[test]
    fn post_dispatch_stop_checks_guard_marker_side_effects() {
        fn code(s:&str)->String { s.split("#[cfg(test)]").next().unwrap().lines()
            .filter(|l|!l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n") }
        let pipeline=code(include_str!("pipeline.rs"));
        let check=["turn_control", "::check(&target.handle.name)?"].concat();
        assert_eq!(pipeline.matches(&check).count(),2);
        let followup = pipeline.find(&["review_conversation::", "followup_prompt("].concat()).unwrap();
        let memory = pipeline[followup..].find(&["if !", "remembered.is_empty()"].concat()).unwrap() + followup;
        let fence = pipeline[followup..memory].rfind(&["if let Err(e) = crate::bot::turn_control::", "check(&target.handle.name) {"].concat()).expect("final cancellation fence missing") + followup;
        for effects in ["remembered", "self_scheduled", "out_attachments", "calendar_proposals"] {
            assert!(pipeline[fence..memory].contains(&format!("{effects}{}", ".clear();")), "pending {effects} escaped the final fence");
        }
        assert!(pipeline[fence..memory].contains(&["review_conversation::", "unfinished_notice("].concat()), "partial status must reach delivery");
        assert!(pipeline[fence..memory].contains(&["followup_answered, ", "!follow_ups.is_empty()"].concat()), "status must distinguish whether review findings exist");
        let scheduler=code(include_str!("../cron/scheduler.rs"));
        assert!(scheduler.contains(&[".and_then(|response| crate::bot::turn_control::", "check(&agent.handle.name).map(|_| response))"].concat()));
        let claude=code(include_str!("claude_cli_dispatcher.rs"));
        assert!(claude.contains(&["return Err(crate::bot::turn_control::", "stop_error(&agent.handle.name));"].concat()));
    }

}
