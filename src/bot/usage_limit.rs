//! Usage limits that are running out: say so once, before they are gone.
//!
//! A vendor that pushes its limits on the turn's stream
//! ([`crate::bot::vendor::UsageLimitSignal`]) warns well before it refuses.
//! [`Board`] turns that into two things: one notice in the main agent's topic
//! per limit and reset period, and a line in the next turns' input so an agent
//! does not hand a batch of work to a model about to stop answering.
//!
//! What happens once a turn IS refused is not here: that is
//! [`crate::bot::dispatcher::DispatchError::RateLimited`], worded in
//! [`crate::bot::failure_text`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use chrono::{DateTime, Datelike, FixedOffset, Utc};
use serde::{Deserialize, Serialize};

use crate::bot::vendor::Vendor;

/// How a vendor describes one limit right now, in vendor-neutral terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LimitState {
    /// Nothing to worry about.
    Clear,
    /// Still answering, close to the limit.
    Near,
    /// Refusing.
    Reached,
}

/// One report of one limit, as it came off a turn's stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// Who reported it ([`Vendor::key`]).
    pub vendor: String,
    /// The model that turn ran on, as configured; `None` = the CLI's default.
    pub model: Option<String>,
    /// How things stand.
    pub state: LimitState,
    /// The vendor's own code for the limit (`five_hour`, …).
    pub limit_type: String,
    /// Unix seconds at which it resets, when the vendor says.
    pub resets_at: Option<i64>,
}

/// Unix seconds → `12/29（二）22:00` in Taipei time.
pub fn taipei_time(unix: i64) -> Option<String> {
    let taipei = FixedOffset::east_opt(8 * 3600)?;
    let t = DateTime::from_timestamp(unix, 0)?.with_timezone(&taipei);
    let day = ["一", "二", "三", "四", "五", "六", "日"][t.weekday().num_days_from_monday() as usize];
    Some(format!("{}（{day}）{}", t.format("%-m/%-d"), t.format("%H:%M")))
}

impl Report {
    /// `claude 的每週額度`. An unknown code is shown as it is, never guessed.
    fn limit_name(&self) -> String {
        let vendor = &self.vendor;
        match self.limit_type.as_str() {
            "five_hour" => format!("{vendor} 的 5 小時額度"),
            "seven_day" => format!("{vendor} 的每週額度"),
            // Some models have a weekly limit of their own, which the
            // percentages in the reply tag do not include.
            other if other.starts_with("seven_day_") => {
                format!("{vendor} 的每週額度（部分模型單獨計算的那一格）")
            }
            other => format!("{vendor} 的額度（{other}）"),
        }
    }

    fn model_name(&self) -> &str {
        self.model.as_deref().unwrap_or("預設模型")
    }

    fn reset_text(&self) -> String {
        match self.resets_at.and_then(taipei_time) {
            Some(t) => format!("{t}（台北時間）重設"),
            None => "廠商沒有說幾點重設".to_string(),
        }
    }

    /// Posted once in the main agent's topic.
    fn notice(&self) -> String {
        format!(
            "⚠️ {} 快到上限，{}。\n\n\
             這是用 {} 跑的那一輪回報的。用完之後，用同一格額度的 agent 會停住，到重設才恢復。\n\
             想先避開：打 /model，按按鈕換成另一個模型。",
            self.limit_name(),
            self.reset_text(),
            self.model_name(),
        )
    }

    /// Put in front of a turn's input for as long as it holds.
    fn input_line(&self) -> String {
        let state = match self.state {
            LimitState::Reached => "已經用完",
            LimitState::Near | LimitState::Clear => "快到上限",
        };
        format!(
            "[kage] {} {state}，{}（用 {} 跑的回合回報）。在那之前不要大量派同一個模型的分身；\
             要派就明確指定別的模型。\n",
            self.limit_name(),
            self.reset_text(),
            self.model_name(),
        )
    }

    /// Identifies one limit in one reset period. The model is left out on
    /// purpose: two models drawing on one limit are one piece of news.
    fn period(&self) -> Period {
        (format!("{}/{}", self.vendor, self.limit_type), self.resets_at.unwrap_or(0))
    }
}

/// One limit in one reset period: `vendor/limit code` and the reset time
/// (0 = the vendor gave none).
type Period = (String, i64);

/// A notice on its way to the chat — see [`Board::post`].
#[derive(Debug, Clone)]
pub struct Notice {
    /// What people read.
    pub text: String,
    period: Period,
}

/// Receives each notice (production: posts it in the main agent's topic).
pub type Notifier = Arc<dyn Fn(Notice) + Send + Sync>;

/// The part of the board that outlives the process.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    /// Periods whose notice reached the chat.
    announced: BTreeSet<Period>,
    /// Limits that are near or reached, by limit.
    active: BTreeMap<String, Report>,
}

impl Kept {
    /// Without what is over by `now`, and without anything that has no reset
    /// time: kept on disk, that could never be told to be over.
    fn lasting(&self, now: DateTime<Utc>) -> Kept {
        let mut kept = self.clone();
        kept.announced.retain(|(_, resets_at)| *resets_at > now.timestamp());
        kept.active.retain(|_, r| r.resets_at.is_some_and(|at| at > now.timestamp()));
        kept
    }
}

#[derive(Default)]
struct Inner {
    path: Option<PathBuf>,
    kept: Kept,
    /// Periods whose notice is being posted. Not kept: a notice that had not
    /// arrived when the process ended is raised again by the next warning.
    posting: BTreeSet<Period>,
    notifier: Option<Notifier>,
    /// Raised before anyone listened.
    waiting: Vec<Notice>,
}

/// What is known about limits running out. One per process ([`global`]).
#[derive(Default)]
pub struct Board {
    inner: Mutex<Inner>,
}

impl Board {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Keep the board in `<data_dir>/usage-limits.json`, starting from what a
    /// previous process left there.
    pub fn keep_in(&self, data_dir: &Path) {
        let path = data_dir.join("usage-limits.json");
        // A missing or unreadable file means nothing is known: the worst case
        // is one repeated notice.
        let earlier: Kept = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let mut inner = self.lock();
        inner.kept.announced.extend(earlier.announced);
        for (limit, report) in earlier.active {
            inner.kept.active.entry(limit).or_insert(report);
        }
        inner.path = Some(path);
    }

    /// Where notices go from now on; anything raised earlier goes there now.
    pub fn set_notifier(&self, notifier: Notifier) {
        let waiting = {
            let mut inner = self.lock();
            inner.notifier = Some(notifier.clone());
            std::mem::take(&mut inner.waiting)
        };
        for notice in waiting {
            notifier(notice);
        }
    }

    /// Take in one report.
    pub fn note(&self, report: Report, now: DateTime<Utc>) {
        let period = report.period();
        let raised = {
            let mut inner = self.lock();
            let before = inner.kept.clone();
            let mut notice = None;
            match report.state {
                // Another model says nothing about a limit it may not use. The
                // same model being served ends a refusal whatever limit it
                // names (reset by hand), but a warning only on its own limit.
                LimitState::Clear => inner.kept.active.retain(|limit, r| {
                    let same_model = r.vendor == report.vendor && r.model == report.model;
                    !(same_model && (r.state == LimitState::Reached || *limit == period.0))
                }),
                // No notice on purpose: the refused turn itself says so.
                LimitState::Reached => {
                    inner.kept.active.insert(period.0, report);
                }
                LimitState::Near => {
                    let text = report.notice();
                    inner.kept.active.insert(period.0.clone(), report);
                    if !inner.kept.announced.contains(&period) && inner.posting.insert(period.clone()) {
                        notice = Some(Notice { text, period });
                    }
                }
            }
            inner.save_if_changed(&before, now);
            match (notice, inner.notifier.clone()) {
                (Some(notice), Some(notifier)) => Some((notifier, notice)),
                (Some(notice), None) => {
                    inner.waiting.push(notice);
                    None
                }
                (None, _) => None,
            }
        };
        if let Some((notifier, notice)) = raised {
            notifier(notice);
        }
    }

    /// Post `notice`: `send` is tried until it reports the message delivered,
    /// waiting `pause(n)` after the n-th refusal. Given up once the limit is
    /// no longer merely near — cleared, used up, or past its reset — because
    /// the text would be wrong by then. Only a delivered notice counts as
    /// announced. Returns whether it was delivered.
    pub async fn post<F, Fut>(&self, notice: &Notice, pause: fn(u32) -> std::time::Duration, send: F) -> bool
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let mut failed = 0u32;
        let delivered = loop {
            if !self.still_near(&notice.period, Utc::now()) {
                break false;
            }
            if send().await {
                break true;
            }
            failed = failed.saturating_add(1);
            tokio::time::sleep(pause(failed)).await;
        };
        let mut inner = self.lock();
        inner.posting.remove(&notice.period);
        if delivered {
            let before = inner.kept.clone();
            inner.kept.announced.insert(notice.period.clone());
            inner.save_if_changed(&before, Utc::now());
        }
        delivered
    }

    fn still_near(&self, period: &Period, now: DateTime<Utc>) -> bool {
        self.lock().kept.active.get(&period.0).is_some_and(|r| {
            r.state == LimitState::Near
                && r.period() == *period
                && r.resets_at.is_none_or(|at| at > now.timestamp())
        })
    }

    /// The lines a turn on `vendor` starts with: one per limit that is near or
    /// reached and has not reset yet, each ending in a newline. `""` normally.
    pub fn input_lines(&self, vendor: Vendor, now: DateTime<Utc>) -> String {
        self.lock()
            .kept
            .active
            .values()
            .filter(|r| r.vendor == vendor.key())
            .filter(|r| r.resets_at.is_none_or(|at| at > now.timestamp()))
            .map(Report::input_line)
            .collect()
    }
}

impl Inner {
    /// Every turn reports its limits, so an unchanged board is not written.
    fn save_if_changed(&self, before: &Kept, now: DateTime<Utc>) {
        let Some(path) = &self.path else { return };
        if self.kept == *before {
            return;
        }
        let written = serde_json::to_string(&self.kept.lasting(now))
            .map_err(std::io::Error::other)
            .and_then(|text| std::fs::write(path, text));
        if let Err(error) = written {
            tracing::warn!(
                target: "kage::usage_limit",
                path = %path.display(),
                error = %error,
                "could not write the limits down — a restart will not know about them"
            );
        }
    }
}

/// The process-wide board.
pub fn global() -> &'static Board {
    static BOARD: OnceLock<Board> = OnceLock::new();
    BOARD.get_or_init(Board::default)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESET: i64 = 1_798_552_800; // 2026-12-29 22:00 Taipei

    fn at(unix: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(unix, 0).unwrap()
    }

    fn report(state: LimitState, model: &str, resets_at: Option<i64>) -> Report {
        Report {
            vendor: Vendor::Claude.key().into(),
            model: Some(model.into()),
            state,
            limit_type: "seven_day_overage_included".into(),
            resets_at,
        }
    }

    fn listening(board: &Board) -> Arc<Mutex<Vec<Notice>>> {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let sink = heard.clone();
        board.set_notifier(Arc::new(move |notice| sink.lock().unwrap().push(notice)));
        heard
    }

    fn no_pause(_: u32) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    #[test]
    fn a_reset_time_reads_as_a_taipei_date_and_clock() {
        assert_eq!(taipei_time(RESET).as_deref(), Some("12/29（二）22:00"));
    }

    #[test]
    fn one_limit_is_announced_once_per_reset_period() {
        let board = Board::default();
        let heard = listening(&board);
        let now = at(RESET - 90_000);
        for _ in 0..3 {
            board.note(report(LimitState::Near, "fable", Some(RESET)), now);
        }
        board.note(report(LimitState::Near, "opus", Some(RESET)), now);
        {
            let heard = heard.lock().unwrap();
            assert_eq!(heard.len(), 1, "{heard:?}");
            let text = &heard[0].text;
            assert!(text.contains("12/29（二）22:00"), "{text}");
            assert!(text.contains("fable") && text.contains("/model"), "{text}");
        }
        board.note(report(LimitState::Near, "fable", Some(RESET + 604_800)), at(RESET + 10));
        assert_eq!(heard.lock().unwrap().len(), 2, "the next period is news again");
    }

    /// Far enough ahead for `post`, which reads the real clock.
    const LATER: i64 = 4_102_495_200;

    /// A restart keeps what was delivered and forgets what was not: a notice
    /// Telegram never took is raised again, and only then does it stop.
    #[tokio::test]
    async fn only_a_delivered_notice_is_not_repeated_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        for (expected, deliver) in [(1, false), (1, true), (0, true)] {
            let board = Board::default();
            board.keep_in(dir.path());
            let heard = listening(&board);
            board.note(report(LimitState::Near, "fable", Some(LATER)), Utc::now());
            let raised = heard.lock().unwrap().clone();
            assert_eq!(raised.len(), expected, "deliver={deliver}");
            if let (true, Some(notice)) = (deliver, raised.first()) {
                assert!(board.post(notice, no_pause, || async { true }).await);
            }
        }
    }

    #[tokio::test]
    async fn a_refused_notice_is_tried_again_until_it_is_no_longer_true() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let board = Board::default();
        let heard = listening(&board);
        board.note(report(LimitState::Near, "fable", Some(LATER)), Utc::now());
        let notice = heard.lock().unwrap()[0].clone();
        let sends = AtomicU32::new(0);
        assert!(board.post(&notice, no_pause, || async { sends.fetch_add(1, Ordering::SeqCst) == 2 }).await);
        assert_eq!(sends.load(Ordering::SeqCst), 3);

        for state in [LimitState::Reached, LimitState::Clear] {
            let board = Board::default();
            let heard = listening(&board);
            board.note(report(LimitState::Near, "fable", Some(LATER)), Utc::now());
            let refused_while_it_changes = || async {
                board.note(report(state, "fable", Some(LATER)), Utc::now());
                false
            };
            assert!(!board.post(&notice, no_pause, refused_while_it_changes).await, "{state:?}");
            board.note(report(LimitState::Near, "fable", Some(LATER)), Utc::now());
            assert_eq!(heard.lock().unwrap().len(), 2, "never delivered, so it is still news");
        }
    }

    #[test]
    fn a_restart_keeps_the_input_line_until_the_limit_resets() {
        let dir = tempfile::tempdir().unwrap();
        let now = at(RESET - 100);
        let board = Board::default();
        board.keep_in(dir.path());
        board.note(report(LimitState::Near, "fable", Some(RESET)), now);
        let line = board.input_lines(Vendor::Claude, now);

        let restarted = Board::default();
        restarted.keep_in(dir.path());
        assert!(!line.is_empty());
        assert_eq!(restarted.input_lines(Vendor::Claude, now), line);
        assert_eq!(restarted.input_lines(Vendor::Claude, at(RESET)), "");
        restarted.note(report(LimitState::Clear, "fable", None), now);

        let again = Board::default();
        again.keep_in(dir.path());
        assert_eq!(again.input_lines(Vendor::Claude, now), "", "cleared stays cleared");
    }

    /// With no reset time nothing could ever end it, so it is not kept.
    #[test]
    fn a_limit_without_a_reset_time_does_not_outlive_the_process() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            let board = Board::default();
            board.keep_in(dir.path());
            assert_eq!(board.input_lines(Vendor::Claude, at(RESET)), "");
            let heard = listening(&board);
            board.note(report(LimitState::Near, "fable", None), at(RESET));
            board.note(report(LimitState::Near, "fable", None), at(RESET));
            assert_eq!(heard.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn a_notice_raised_before_anyone_listens_is_posted_later() {
        let board = Board::default();
        board.note(report(LimitState::Near, "fable", Some(RESET)), at(RESET - 100));
        assert_eq!(listening(&board).lock().unwrap().len(), 1);
        assert_eq!(listening(&board).lock().unwrap().len(), 0, "and only once");
    }

    #[test]
    fn the_input_line_holds_until_the_reset_or_until_the_same_model_is_clear() {
        let board = Board::default();
        let now = at(RESET - 100);
        assert_eq!(board.input_lines(Vendor::Claude, now), "");
        board.note(report(LimitState::Near, "fable", Some(RESET)), now);
        let line = board.input_lines(Vendor::Claude, now);
        assert!(line.contains("快到上限") && line.contains("12/29（二）22:00"), "{line}");
        assert!(line.ends_with('\n') && line.lines().count() == 1, "{line:?}");
        assert_eq!(board.input_lines(Vendor::Codex, now), "", "another vendor's turns are not told");
        assert_eq!(board.input_lines(Vendor::Claude, at(RESET)), "", "over once it has reset");

        board.note(report(LimitState::Clear, "opus", None), now);
        assert_ne!(board.input_lines(Vendor::Claude, now), "", "another model says nothing about this limit");
        board.note(report(LimitState::Clear, "fable", None), now);
        assert_eq!(board.input_lines(Vendor::Claude, now), "", "reset by hand");
    }

    #[test]
    fn another_limit_being_clear_ends_a_refusal_but_not_a_warning() {
        for (state, still_told) in [(LimitState::Near, true), (LimitState::Reached, false)] {
            let board = Board::default();
            let now = at(RESET - 100);
            board.note(report(state, "fable", Some(RESET)), now);
            let mut other = report(LimitState::Clear, "fable", Some(RESET - 50));
            other.limit_type = "five_hour".into();
            board.note(other, now);
            assert_eq!(!board.input_lines(Vendor::Claude, now).is_empty(), still_told, "{state:?}");
        }
    }

    #[test]
    fn a_reached_limit_is_in_the_input_but_not_announced_twice() {
        let board = Board::default();
        let heard = listening(&board);
        let now = at(RESET - 100);
        board.note(report(LimitState::Reached, "fable", Some(RESET)), now);
        assert!(board.input_lines(Vendor::Claude, now).contains("已經用完"));
        assert_eq!(heard.lock().unwrap().len(), 0, "the refused turn already said so");
    }

    #[test]
    fn an_unknown_limit_code_is_shown_not_guessed() {
        let mut r = report(LimitState::Near, "fable", None);
        r.limit_type = "lunar_cycle".into();
        assert!(r.notice().contains("lunar_cycle"), "{}", r.notice());
        assert!(r.notice().contains("沒有說幾點重設"), "{}", r.notice());
        r.limit_type = "five_hour".into();
        assert!(r.notice().contains("5 小時額度"), "{}", r.notice());
        r.limit_type = "seven_day".into();
        assert!(r.notice().contains("每週額度 快到上限"), "{}", r.notice());
    }

    /// Call site: production has to load the file and say where notices go,
    /// or every warning waits for ever.
    #[test]
    fn the_process_keeps_the_board_on_disk_and_posts_its_notices() {
        let main: String = include_str!("../main.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for call in ["global().keep_in(&data_dir)", "global().set_notifier(", "global().post(&notice"] {
            assert!(main.contains(&format!("usage_limit::{call}")), "main.rs no longer calls {call}");
        }
    }
}
