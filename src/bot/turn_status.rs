//! Presentation state for a single delivery. No footer is ever returned to the
//! pipeline. Only the transport receives decorated text. Serializing writes
//! also prevents a late timer or tag refresh from resurrecting a stale row.
use super::outbound::Tg;
use super::stream::{EditOutcome, SendOutcome, TgSender};
use chrono::{DateTime, Utc};
use std::sync::Arc;
use teloxide::{prelude::*, types::InlineKeyboardMarkup};
use tokio::{
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub(super) struct Target {
    pub chat: i64,
    pub thread: Option<i32>,
    pub reply: Option<i32>,
}
#[async_trait::async_trait]
trait Channel: Send + Sync {
    async fn put(
        &self,
        target: Target,
        id: Option<i32>,
        text: &str,
        keyboard: Option<InlineKeyboardMarkup>,
    ) -> Result<i32, EditOutcome>;
}

struct Telegram(Tg, reqwest::Client);
#[async_trait::async_trait]
impl Channel for Telegram {
    async fn put(
        &self,
        to: Target,
        id: Option<i32>,
        text: &str,
        keyboard: Option<InlineKeyboardMarkup>,
    ) -> Result<i32, EditOutcome> {
        if let (Some(mid), Some(keys)) = (id, keyboard) {
            super::tg_quota::global().acquire(to.chat).await;
            return match self
                .0
                .edit(ChatId(to.chat), teloxide::types::MessageId(mid), text)
                .reply_markup(keys)
                .await
            {
                Ok(_) => Ok(mid),
                Err(teloxide::RequestError::RetryAfter(d)) => Err(EditOutcome::RetryAfter(d)),
                Err(e) if e.to_string().contains("message is not modified") => Ok(mid),
                Err(_) => Err(EditOutcome::Failed),
            };
        }
        let tx = self.0.stream_sender(&self.1, to.chat, to.thread, to.reply);
        if let Some(mid) = id {
            match tx.edit_message(mid, text).await {
                EditOutcome::Delivered => Ok(mid),
                other => Err(other),
            }
        } else {
            match tx.send_message(text).await {
                SendOutcome::Sent(mid) => Ok(mid),
                SendOutcome::RetryAfter(d) => Err(EditOutcome::RetryAfter(d)),
                SendOutcome::Failed => Err(EditOutcome::Failed),
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum End {
    Done,
    Blocked,
    Care,
    Failed,
    Pending,
    Cancelled,
    Timeout,
    Unconfirmed,
    Limited,
    Missing,
}
impl End {
    pub fn after_delivery(self, failed: bool) -> Self {
        if failed && !matches!(self, Self::Care) {
            Self::Failed
        } else {
            self
        }
    }
    pub fn failure(e: &super::pipeline::PipelineError) -> Self {
        use super::dispatcher::DispatchError::*;
        use super::pipeline::PipelineError::Dispatch;
        match e {
            Dispatch(Cancelled(_)) => Self::Cancelled,
            Dispatch(Timeout(_)) => Self::Timeout,
            Dispatch(StopUnconfirmed { .. }) => Self::Unconfirmed,
            Dispatch(RateLimited { .. }) => Self::Limited,
            Dispatch(NoOutput { .. }) => Self::Missing,
            _ => Self::Failed,
        }
    }
    fn line(self, secs: u64, count: usize, scheduled: Option<DateTime<Utc>>) -> String {
        match self {
            Self::Done => {
                if let Some(at) = scheduled {
                    let zone = crate::cron::taipei_offset();
                    let local = at.with_timezone(&zone);
                    let fmt = if local.date_naive() == Utc::now().with_timezone(&zone).date_naive()
                    {
                        "%H:%M"
                    } else {
                        "%m/%d %H:%M"
                    };
                    format!("✅ 這輪完畢，已排 {} 接著做", local.format(fmt))
                } else {
                    let n = if count > 0 {
                        format!("｜共 {count} 則")
                    } else {
                        String::new()
                    };
                    format!("✅ 回答完畢｜{} 分 {} 秒{n}", secs / 60, secs % 60)
                }
            }
            Self::Care => "💬 這輪已結束".into(),
            Self::Blocked => "🔒 已受阻｜權限或審查限制".into(),
            Self::Failed => "❌ 失敗｜處理或傳送未完成".into(),
            Self::Pending => "❌ 尚未送達｜已保留待重試".into(),
            Self::Cancelled => "⛔ 已中斷｜已完成的操作不會自動復原".into(),
            Self::Unconfirmed => "⚠️ 中斷未確認｜執行端可能仍在工作".into(),
            Self::Timeout => "⌛ 已逾時".into(),
            Self::Limited => "❌ 失敗｜模型額度用盡".into(),
            Self::Missing => "❌ 失敗｜模型沒有回覆".into(),
        }
    }
}

#[derive(Clone)]
struct Frame {
    to: Target,
    id: i32,
    body: String,
    decorated: bool,
    keys: Option<InlineKeyboardMarkup>,
}
#[derive(Default)]
struct Screen {
    tail: Option<Frame>,
    stale: Vec<Frame>,
    done: Option<bool>,
    count: usize,
    next: Option<DateTime<Utc>>,
    last: Option<(Instant, String)>,
    cooldown: Option<Instant>,
}
#[derive(Default)]
struct Activity {
    agent: String,
    ids: std::collections::HashSet<String>,
    last: Option<DateTime<Utc>>,
}
pub(super) struct Turn {
    io: Arc<dyn Channel>,
    to: Target,
    start: Instant,
    screen: Mutex<Screen>,
    activity: std::sync::Mutex<Activity>,
}
use super::outbound::with_turn_footer as decorate;
pub(super) fn running(agent: &str, secs: u64, n: usize, at: Option<DateTime<Utc>>) -> String {
    let when = at
        .map(|t| {
            t.with_timezone(&crate::cron::taipei_offset())
                .format("%H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "—".into());
    let steps = if n == 0 { "—".into() } else { n.to_string() };
    let mins = if secs < 60 {
        "未滿 1 分".into()
    } else {
        format!("已 {} 分", secs / 60)
    };
    let short: String = agent.chars().filter(|c| !c.is_control()).take(24).collect();
    let name = if short.is_empty() { "—" } else { &short };
    format!("⏳ {name}｜{mins}\n🔧 動作 {steps}｜最後 {when}")
}
impl Turn {
    fn new(io: Arc<dyn Channel>, to: Target, card: Option<i32>, start: Instant) -> Arc<Self> {
        let tail = card.map(|id| Frame {
            to,
            id,
            body: String::new(),
            decorated: true,
            keys: None,
        });
        Arc::new(Self {
            io,
            to,
            start,
            screen: Mutex::new(Screen {
                tail,
                ..Default::default()
            }),
            activity: Default::default(),
        })
    }
    pub fn telegram(bot: Tg, to: Target, card: Option<i32>, start: Instant) -> Arc<Self> {
        let turn = Self::new(
            Arc::new(Telegram(bot, crate::http::client())),
            to,
            card,
            start,
        );
        let weak = Arc::downgrade(&turn);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let Some(t) = weak.upgrade() else { break };
                if !t.tick().await {
                    break;
                }
            }
        });
        turn
    }
    pub async fn begin(&self, name: &str) {
        self.activity.lock().unwrap().agent = name.into();
        self.tick().await;
    }
    pub fn action(&self, id: String) {
        let mut a = self.activity.lock().unwrap();
        if !id.is_empty() && a.ids.insert(id) {
            a.last = Some(Utc::now());
        }
    }
    pub async fn delivered(&self, count: usize) {
        self.screen.lock().await.count = count;
    }
    pub async fn booked(&self, at: Option<DateTime<Utc>>) {
        self.screen.lock().await.next = at;
    }
    fn progress(&self, s: &mut Screen, now: Instant) -> String {
        if let Some((last, line)) = &s.last
            && now.duration_since(*last) < Duration::from_secs(60)
        {
            return line.clone();
        }
        let a = self.activity.lock().unwrap();
        let line = running(
            &a.agent,
            now.duration_since(self.start).as_secs(),
            a.ids.len(),
            a.last,
        );
        s.last = Some((now, line.clone()));
        line
    }
    async fn tick(&self) -> bool {
        let Ok(mut s) = self.screen.try_lock() else {
            return true;
        };
        if s.done.is_some() {
            return false;
        }
        let Some(f) = s.tail.clone() else { return true };
        let now = Instant::now();
        if s.cooldown.is_some_and(|t| t > now) {
            return true;
        }
        let last = s.last.clone();
        let line = self.progress(&mut s, now);
        if last.as_ref().is_some_and(|(_, l)| l == &line) {
            return true;
        }
        if self
            .write(&mut s, f.to, Some(f.id), &decorate(&f.body, &line), f.keys)
            .await
            .is_err()
        {
            s.last = last;
        } else if let Some(f) = s.tail.as_mut() {
            f.decorated = true;
        }
        true
    }
    async fn write(
        &self,
        s: &mut Screen,
        to: Target,
        id: Option<i32>,
        text: &str,
        keys: Option<InlineKeyboardMarkup>,
    ) -> Result<i32, EditOutcome> {
        let now = Instant::now();
        if let Some(at) = s.cooldown
            && at > now
        {
            return Err(EditOutcome::RetryAfter(at - now));
        }
        let out = self.io.put(to, id, text, keys).await;
        if let Err(EditOutcome::RetryAfter(wait)) = out {
            s.cooldown = Some(Instant::now() + wait);
        }
        out
    }
    async fn clean(&self, s: &mut Screen) {
        for old in std::mem::take(&mut s.stale) {
            let raw = if old.body.is_empty() {
                "↳"
            } else {
                &old.body
            };
            if self
                .write(s, old.to, Some(old.id), raw, old.keys.clone())
                .await
                .is_err()
            {
                s.stale.push(old);
            }
        }
    }
    async fn move_to(&self, s: &mut Screen, frame: Frame) {
        if let Some(old) = s.tail.replace(frame)
            && old.decorated
            && Some(old.id) != s.tail.as_ref().map(|f| f.id)
        {
            s.stale.push(old);
        }
        self.clean(s).await;
    }
    // A non-streamed message already arrived with its own keyboard. Adopt
    // the clean source, never the rendered status from an earlier message.
    pub async fn adopt(
        &self,
        thread: Option<i32>,
        id: i32,
        body: String,
        keys: Option<InlineKeyboardMarkup>,
    ) {
        let mut s = self.screen.lock().await;
        let to = Target {
            thread,
            reply: if thread == self.to.thread {
                self.to.reply
            } else {
                None
            },
            ..self.to
        };
        s.count += 1;
        self.move_to(
            &mut s,
            Frame {
                to,
                id,
                body,
                keys,
                decorated: false,
            },
        )
        .await;
    }
    pub async fn fail(&self, end: End, explanation: String) -> bool {
        // The ledger may include raw vendor diagnostics. Only show classified
        // advice for known conditions, never the raw payload in a group.
        let detail = match end {
            End::Timeout | End::Missing => explanation
                .split("（原始訊息")
                .next()
                .unwrap_or_default()
                .trim()
                .chars()
                .take(128)
                .collect(),
            End::Failed if explanation == super::claude_cli_dispatcher::AUTH_EXPIRED_HINT => {
                explanation
            }
            _ => String::new(),
        };
        self.complete(end, Instant::now(), &detail).await
    }
    pub async fn finish(&self, end: End) -> bool {
        self.finish_at(end, Instant::now()).await
    }
    async fn finish_at(&self, end: End, now: Instant) -> bool {
        self.complete(end, now, "").await
    }
    async fn complete(&self, end: End, now: Instant, detail: &str) -> bool {
        let mut s = self.screen.lock().await;
        if let Some(sent) = s.done {
            return sent;
        }
        let elapsed = now.duration_since(self.start);
        let mut line = end.line(elapsed.as_secs(), s.count, s.next);
        if !detail.is_empty() {
            line = format!("{detail}\n{line}");
        }
        let tail = s.tail.clone();
        let to = tail.as_ref().map_or(self.to, |f| f.to);
        // Never follow a sensitive notice with a separate notification, even
        // if Telegram rejected the original message or an edit.
        let quiet = matches!(end, End::Care);
        let new_notice = !quiet && elapsed > Duration::from_secs(180);
        // Retry only explicit flood refusals. A lost send receipt is ambiguous.
        let mut separate = new_notice || tail.is_none();
        let mut notice_attempted = false;
        for _ in 0..3 {
            if let Some(at) = s.cooldown {
                if at.saturating_duration_since(Instant::now()) > Duration::from_secs(60) {
                    break;
                }
                tokio::time::sleep_until(at).await;
            }
            let result = if let Some(f) = &tail
                && !separate
            {
                self.write(
                    &mut s,
                    to,
                    Some(f.id),
                    &decorate(&f.body, &line),
                    f.keys.clone(),
                )
                .await
            } else {
                if quiet || notice_attempted {
                    break;
                }
                notice_attempted = true;
                self.write(&mut s, to, None, &line, None).await
            };
            match result {
                Ok(_) => {
                    if separate
                        && let Some(f) = s.tail.take()
                        && f.decorated
                    {
                        s.stale.push(f);
                    }
                    self.clean(&mut s).await;
                    if !s.stale.is_empty()
                        && let Some(at) = s.cooldown
                        && at.saturating_duration_since(Instant::now()) <= Duration::from_secs(60)
                    {
                        tokio::time::sleep_until(at).await;
                        self.clean(&mut s).await;
                    }
                    s.done = Some(true);
                    if !s.stale.is_empty() {
                        tracing::warn!(count = s.stale.len(), "status cleanup incomplete");
                    }
                    return true;
                }
                Err(EditOutcome::RetryAfter(_)) => {
                    if separate {
                        notice_attempted = false;
                    }
                    continue;
                }
                Err(_) if !separate => separate = true,
                Err(_) if new_notice && tail.is_some() => separate = false,
                Err(_) => break,
            }
        }
        s.done = Some(false);
        tracing::warn!("turn completion not confirmed");
        false
    }
}
#[async_trait::async_trait]
impl super::dispatcher::DispatchObserver for Turn {
    async fn on_dispatch_started(&self, agent: &str) {
        self.begin(agent).await;
    }
    async fn on_phase(&self, phase: super::dispatcher::PhaseEvent) {
        if let super::dispatcher::PhaseEvent::Action(id) = phase {
            self.action(id);
        }
    }
}
#[async_trait::async_trait]
impl TgSender for Turn {
    async fn send_message(&self, text: &str) -> SendOutcome {
        let mut s = self.screen.lock().await;
        if s.done.is_some() {
            return SendOutcome::Failed;
        }
        let card = s.tail.as_ref().filter(|f| f.body.is_empty()).map(|f| f.id);
        let shown = decorate(text, &self.progress(&mut s, Instant::now()));
        let mut res = self.write(&mut s, self.to, card, &shown, None).await;
        if card.is_some() && res == Err(EditOutcome::Failed) {
            res = self.write(&mut s, self.to, None, &shown, None).await;
        }
        match res {
            Ok(id) => {
                s.count += 1;
                self.move_to(
                    &mut s,
                    Frame {
                        to: self.to,
                        id,
                        body: text.into(),
                        decorated: true,
                        keys: None,
                    },
                )
                .await;
                SendOutcome::Sent(id)
            }
            Err(EditOutcome::RetryAfter(d)) => SendOutcome::RetryAfter(d),
            _ => SendOutcome::Failed,
        }
    }
    async fn edit_message(&self, id: i32, text: &str) -> EditOutcome {
        let mut s = self.screen.lock().await;
        if s.done.is_some() {
            return EditOutcome::Failed;
        }
        let is_last = s.tail.as_ref().is_some_and(|f| f.id == id);
        let shown = if is_last {
            decorate(text, &self.progress(&mut s, Instant::now()))
        } else {
            text.to_owned()
        };
        match self.write(&mut s, self.to, Some(id), &shown, None).await {
            Ok(_) => {
                if let Some(f) = s.tail.as_mut().filter(|f| f.id == id) {
                    f.body = text.into();
                }
                s.stale.retain(|f| f.id != id);
                EditOutcome::Delivered
            }
            Err(e) => e,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    #[derive(Default)]
    struct Fake {
        rows: std::sync::Mutex<BTreeMap<i32, String>>,
        calls: std::sync::atomic::AtomicUsize,
        fail: std::sync::atomic::AtomicBool,
        flood: std::sync::atomic::AtomicBool,
    }
    impl Fake {
        fn rows(&self) -> Vec<String> {
            self.rows.lock().unwrap().values().cloned().collect()
        }
    }
    #[async_trait::async_trait]
    impl Channel for Fake {
        async fn put(
            &self,
            _: Target,
            id: Option<i32>,
            text: &str,
            _: Option<InlineKeyboardMarkup>,
        ) -> Result<i32, EditOutcome> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.flood.swap(false, std::sync::atomic::Ordering::Relaxed) {
                return Err(EditOutcome::RetryAfter(Duration::from_millis(3)));
            }
            if self.fail.swap(false, std::sync::atomic::Ordering::Relaxed) {
                return Err(EditOutcome::Failed);
            }
            let mut rows = self.rows.lock().unwrap();
            let id = id.unwrap_or(rows.len() as i32 + 1);
            rows.insert(id, text.to_owned());
            Ok(id)
        }
    }
    fn fixture() -> (Arc<Fake>, Arc<Turn>) {
        let io = Arc::new(Fake::default());
        let turn = Turn::new(
            io.clone(),
            Target {
                chat: 41,
                thread: Some(22),
                reply: Some(4),
            },
            None,
            Instant::now(),
        );
        (io, turn)
    }
    /// Exercise the real pump, cleanup, delivery plan and final turn footer.
    /// Comparing every row catches both repeated and missing text at the join.
    async fn check_mention_rows(head: &str, tail: &str, clean_count: usize) {
        use crate::bot::{outbound, pipeline, stream};
        use crate::config::RoleSpec;
        let roles = std::collections::HashMap::from([(
            "tester".into(),
            RoleSpec {
                chat_id: 41,
                user_id: Some(5),
                full_access: false,
                scope: vec![],
                display_name: Some("Tester".into()),
                username: None,
            },
        )]);
        let (io, turn) = fixture();
        let raw = format!(
            "START\n{head}\n[KAGE_REMEMBER: {}]\n{tail} END",
            "m".repeat(200)
        );
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(Ok(raw)).await.unwrap();
        drop(tx);
        let live = stream::StreamPump::new(turn.as_ref())
            .pump(rx, "")
            .await
            .unwrap();
        let (clean, notes) = pipeline::extract_remember_markers(&live.text);
        let chunks = pipeline::split_reply(&clean);
        assert_eq!(notes.len(), 1);
        assert_eq!(chunks.len(), clean_count);
        assert_eq!(live.segments.len(), 2);
        let plan = stream::plan_after_stream(
            &live.segment_message_ids,
            &live.unsent_segments,
            &live.segments,
            &chunks,
            true,
            true,
        );
        assert!(!plan.send_continuations);
        match plan.rewrite {
            stream::StreamRewrite::Segments(pairs) => {
                for (_, id, chunk) in pairs {
                    if crate::bot::mention::expand_mention_placeholders(chunk, &roles).had_mentions
                    {
                        assert_eq!(turn.edit_message(id, chunk).await, EditOutcome::Delivered);
                    }
                }
            }
            stream::StreamRewrite::Nothing => {}
            stream::StreamRewrite::Whole => panic!("live segments must not be replaced wholesale"),
        }
        assert!(turn.finish(End::Done).await);
        let rows = io.rows();
        assert_eq!(rows.len(), 2);
        let screen = rows.join("");
        assert_eq!(screen.matches("START").count(), 1, "duplicated prefix");
        assert_eq!(screen.matches("END").count(), 1);
        assert!(!screen.contains("[KAGE_"));
        assert!(!rows[0].contains("⏳"));
        assert_eq!(rows[1].matches("✅ 回答完畢").count(), 1);
        let mut links = 0;
        for (row, original) in rows.iter().zip(&live.segments) {
            let body = row.split("\n\n<i>").next().unwrap();
            assert!(body == original, "post-stream edit moved the boundary");
            let rendered = outbound::finalize_with(body, &roles).text;
            links += rendered.matches("tg://user?id=5").count();
        }
        assert_eq!(links, 1);
    }

    #[tokio::test]
    async fn mention_cleanup_cannot_copy_the_whole_reply_into_the_tail() {
        check_mention_rows(
            &"a".repeat(400),
            &("b".repeat(2960) + " {{mention:tester}}"),
            1,
        )
        .await;
    }

    #[tokio::test]
    async fn mention_cleanup_keeps_both_boundaries_even_when_counts_match() {
        let text = "文🙂".repeat(1200);
        check_mention_rows("{{mention:tester}}", &text, 2).await;
        check_mention_rows("首段", &(text + "{{mention:tester}}"), 2).await;
    }

    #[tokio::test]
    async fn terminal_lands_once_on_last_reply() {
        let (io, t) = fixture();
        t.send_message("answer").await;
        assert!(t.finish(End::Done).await);
        t.finish(End::Failed).await;
        let rows = io.rows();
        assert!(
            rows.len() == 1 && rows[0].contains("✅ 回答完畢") && !rows[0].contains("⏳"),
            "missing or duplicate terminal"
        );
    }
    #[tokio::test]
    async fn rollover_removes_previous_and_ignores_late_edit() {
        let (io, t) = fixture();
        t.send_message("first").await;
        t.send_message("second").await;
        assert_eq!(io.rows()[0], "first", "old row still has status");
        t.edit_message(1, "corrected").await;
        assert_eq!(io.rows()[0], "corrected");
        assert!(io.rows()[1].contains("⏳"));
        t.finish(End::Done).await;
        assert!(io.rows()[1].contains("共 2 則"));
    }
    #[tokio::test]
    async fn footer_never_enters_reply_or_log() {
        let (io, t) = fixture();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(Ok("plain answer".to_string())).await.unwrap();
        drop(tx);
        let pump = crate::bot::stream::StreamPump::new(t.as_ref());
        let reply = pump.pump(rx, "").await.unwrap();
        assert!(io.rows()[0].contains("⏳"));
        let dir = tempfile::tempdir().unwrap();
        crate::bot::pipeline::append_conversation_turn(dir.path(), "agent", &reply.text, None)
            .unwrap();
        let turns = crate::bot::pipeline::read_recent_conversation_turns(dir.path(), 1);
        assert_eq!(
            turns[0]["text"], "plain answer",
            "status leaked to persisted log"
        );
        assert_eq!(reply.text, "plain answer", "status leaked to log input");
        assert_eq!(reply.segments, ["plain answer"]);
    }
    #[tokio::test]
    async fn long_turn_uses_one_new_notification() {
        let (io, t) = fixture();
        t.send_message("answer").await;
        t.finish_at(End::Done, t.start + Duration::from_secs(181))
            .await;
        t.finish(End::Done).await;
        let rows = io.rows();
        assert_eq!(rows.len(), 2, "one notification only");
        assert_eq!(rows[0], "answer");
        assert!(rows[1].starts_with("✅ 回答完畢"));
    }
    #[test]
    fn vendor_sources_match_producers_and_observer() {
        use crate::bot::vendor::{ActionSource, Vendor};
        use crate::config::DispatcherKind as K;
        fn production(src: &str) -> String {
            src.split("#[cfg(test)]\nmod ")
                .next()
                .unwrap()
                .lines()
                .map(|l| l.split("//").next().unwrap())
                .collect::<String>()
                .split_whitespace()
                .collect()
        }
        for (kind, src, source) in [
            (
                K::CodexAppServer,
                include_str!("codex_app_server.rs"),
                ActionSource::ItemStarted,
            ),
            (
                K::Claude,
                include_str!("claude_cli_dispatcher.rs"),
                ActionSource::ToolUse,
            ),
        ] {
            assert_eq!(Vendor::action_source(kind), source);
            assert!(Vendor::action_started(kind, Some("1")).is_some());
            assert!(Vendor::action_started(kind, None).is_none());
            assert!(Vendor::action_started(kind, Some(" ")).is_none());
            assert!(production(src).contains(&["Vendor::action", "_started("].concat()));
        }
        for kind in [K::Codex, K::Gemini] {
            assert!(
                matches!(Vendor::action_source(kind),ActionSource::NotApplicable(s) if !s.is_empty())
            );
            assert!(Vendor::action_started(kind, Some("1")).is_none());
        }
        let runner = production(include_str!("teloxide_runner.rs"));
        for parts in [
            ["self.status.", "action(id)"],
            ["self.status.", "begin(agent).await;"],
            [
                "status.",
                "finish(ending.after_delivery(delivery.is_err()))",
            ],
            ["ifsafety{ending=", "End::Care;"],
            ["looks_safety_critical(asked,reasons)", "=>End::Care,"],
            ["StreamPump::new(", "status.as_ref())"],
        ] {
            assert!(
                runner.contains(&parts.concat()),
                "missing connection {:?}",
                parts
            );
        }
    }
    #[tokio::test]
    async fn progress_deduplicates_and_skips_edits_in_same_minute() {
        let (io, t) = fixture();
        t.begin("agent").await;
        t.action("id".into());
        t.action("id".into());
        t.action("".into());
        t.send_message("body").await;
        assert!(io.rows()[0].contains("動作 1｜最後 "));
        assert!(!io.rows()[0].contains("最後 —"));
        let calls = io.calls.load(std::sync::atomic::Ordering::Relaxed);
        t.tick().await;
        assert_eq!(io.calls.load(std::sync::atomic::Ordering::Relaxed), calls);
        let mut s = t.screen.lock().await;
        let start = s.last.as_ref().unwrap().0;
        t.action("id2".into());
        assert!(
            t.progress(&mut s, start + Duration::from_secs(59))
                .contains("動作 1")
        );
        assert!(
            t.progress(&mut s, start + Duration::from_secs(60))
                .contains("動作 2")
        );
        assert!(running("", 0, 0, None).contains("動作 —｜最後 —"));
    }
    #[tokio::test]
    async fn notification_threshold_and_schedule() {
        let (io, t) = fixture();
        t.send_message("reply").await;
        t.booked(Some(Utc::now() + chrono::Duration::hours(1)))
            .await;
        t.finish_at(End::Done, t.start + Duration::from_secs(180))
            .await;
        assert_eq!(io.rows().len(), 1);
        assert!(io.rows()[0].contains("已排"));
        assert!(!t.tick().await);
        assert_eq!(t.edit_message(1, "late").await, EditOutcome::Failed);
    }
    #[tokio::test]
    async fn terminal_errors_and_edited_message_fallback() {
        for (end, expected) in [
            (End::Cancelled, "已中斷"),
            (End::Unconfirmed, "中斷未確認"),
            (End::Timeout, "已逾時"),
            (End::Blocked, "受阻"),
            (End::Limited, "額度"),
            (End::Failed, "失敗"),
            (End::Pending, "尚未送達"),
            (End::Missing, "沒有回覆"),
        ] {
            let (io, t) = fixture();
            t.send_message("answer").await;
            io.fail.store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(t.finish(end).await);
            let rows = io.rows();
            assert_eq!(rows[0], "answer");
            assert!(rows[1].contains(expected));
            assert!(!rows[1].contains("✅"));
        }
    }
    #[tokio::test]
    async fn split_preserves_full_body_and_closes_code_before_footer() {
        let (io, t) = fixture();
        let body = "🛰".repeat(4000);
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(Ok(body.clone())).await.unwrap();
        drop(tx);
        let reply = super::super::stream::StreamPump::new(t.as_ref())
            .pump(rx, "")
            .await
            .unwrap();
        t.finish(End::Done).await;
        assert_eq!(reply.text, body);
        assert_eq!(super::super::pipeline::split_reply(&body).concat(), body);
        let rows = io.rows();
        assert!(rows.len() >= 3);
        assert!(rows.iter().all(|r| r.encode_utf16().count() <= 4096));
        assert!(rows.iter().all(|r| !r.contains("⏳")));
        let code = decorate("```rust\nlet a=0;\n", "status");
        assert!(crate::bot::tg_render::html_balanced(&code));
        assert!(code.ends_with("<i>status</i>"));
        assert!(!code.contains("status</i></"));
    }

    #[tokio::test]
    async fn flood_waits_and_simultaneous_turns_never_share_progress() {
        let (a, first) = fixture();
        let (b, second) = fixture();
        first.begin("alpha").await;
        second.begin("beta").await;
        tokio::join!(first.send_message("A"), second.send_message("B"));
        assert!(a.rows()[0].contains("alpha") && b.rows()[0].contains("beta"));
        a.flood.store(true, std::sync::atomic::Ordering::Relaxed);
        let (ok, also) = tokio::join!(first.finish(End::Done), first.finish(End::Cancelled));
        assert!(ok && also);
        assert_eq!(a.rows().len(), 1);
        assert!(!a.rows()[0].contains("⏳") && b.rows()[0].contains("⏳"));
        assert_eq!(a.calls.load(std::sync::atomic::Ordering::Relaxed), 3);
    }
    #[tokio::test]
    async fn failed_booking_and_dropped_notice_do_not_duplicate() {
        let (io, t) = fixture();
        t.send_message("answer").await;
        t.booked(None).await;
        io.fail.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(
            t.finish_at(End::Done, t.start + Duration::from_secs(181))
                .await
        );
        assert_eq!(io.rows().len(), 1);
        assert!(io.rows()[0].contains("回答完畢") && !io.rows()[0].contains("已排"));
        assert_eq!(io.calls.load(std::sync::atomic::Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn care_stays_neutral_and_inline_even_on_delivery_errors() {
        for secs in [1, 181] {
            for failed in [false, true] {
                let (io, t) = fixture();
                let body = crate::bot::teloxide_runner::blocked_notice("test", 2, "internal", true);
                t.adopt(Some(22), 1, body.clone(), None).await;
                let end = End::Care.after_delivery(failed);
                assert!(t.finish_at(end, t.start + Duration::from_secs(secs)).await);
                let rows = io.rows();
                assert_eq!(rows.len(), 1);
                assert!(rows[0].starts_with(&body) && rows[0].contains("這輪已結束"));
                assert!(!rows[0].contains("受阻") && !rows[0].contains("失敗"));
                assert_eq!(io.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
            }
        }
        let (io, t) = fixture();
        t.adopt(Some(22), 1, "notice".into(), None).await;
        io.fail.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(!t.finish(End::Care).await);
        assert_eq!(io.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        let (io, t) = fixture();
        assert!(!t.finish(End::Care.after_delivery(true)).await);
        assert_eq!(io.calls.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
    #[tokio::test]
    async fn sessionless_observer_reports_only_action_ids() {
        use crate::bot::dispatcher::{DispatchObserver, PhaseEvent};
        let (io, t) = fixture();
        t.on_dispatch_started("batch").await;
        t.on_phase(PhaseEvent::Reasoning).await;
        t.on_phase(PhaseEvent::RunningCommand("private-command".to_owned()))
            .await;
        t.on_phase(PhaseEvent::Action("first-private-id".to_owned()))
            .await;
        t.on_phase(PhaseEvent::Action("first-private-id".to_owned()))
            .await;
        t.send_message("answer").await;
        let visible = io.rows().join("");
        assert!(visible.contains("batch") && visible.contains("動作 1"));
        assert!(!visible.contains("private"));
    }
    #[test]
    fn split_before_control_line_keeps_marker_whole() {
        use crate::bot::stream::size_boundary;
        let mut s = "a".repeat(3200);
        s.push('\n');
        s.push_str(&"a".repeat(292));
        let first = s.len();
        s.push_str(&["[KAGE_", "EXAMPLE: long test control value]"].concat());
        assert_eq!(size_boundary(&s), Some(first));
        assert_eq!(size_boundary(&"🛰".repeat(1750)), None);
        assert_eq!(size_boundary(&"🛰".repeat(1751)), Some(7000));
    }
    #[tokio::test]
    async fn delayed_edit_cannot_replace_terminal_and_keyboard_stays_on_adopted_frame() {
        let (io, t) = fixture();
        t.send_message("first").await;
        let keys = InlineKeyboardMarkup::default();
        t.adopt(Some(22), 2, "clean".to_string(), Some(keys.clone()))
            .await;
        let s = t.screen.lock().await;
        let f = s.tail.as_ref().unwrap();
        assert_eq!(f.keys.as_ref(), Some(&keys));
        assert_eq!(s.count, 2);
        drop(s);
        assert!(t.finish(End::Done).await);
        assert_eq!(io.rows()[0], "first");
        assert!(io.rows()[1].contains("共 2 則"));
        assert_eq!(t.edit_message(1, "late").await, EditOutcome::Failed);
        assert_eq!(t.edit_message(2, "late").await, EditOutcome::Failed);
    }
}
