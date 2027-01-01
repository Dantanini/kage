
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::bot::job_tier::JobTier;
use crate::bot::quota::QuotaSnapshot;

use super::taipei_offset;

/// Default local stop time when the job does not say.
pub const DEFAULT_DEADLINE: &str = "07:00";
/// Default number of re-dispatches after a failed verify.
pub const DEFAULT_MAX_RETRIES: u32 = 2;
/// How long to wait after a dispatch error before trying again.
pub const ERROR_BACKOFF_MINUTES: i64 = 60;
/// Dispatch errors in a row that stop the run.
pub const MAX_CONSECUTIVE_ERRORS: u32 = 2;
/// Pause when the 5-hour window has this much (percent) or less left.
pub const FIVE_HOUR_FLOOR: f32 = 10.0;
/// Pause when the weekly window has this much (percent) or less left.
pub const WEEKLY_FLOOR: f32 = 20.0;
/// Fallback pause when a low window does not say when it resets.
pub const UNKNOWN_RESET_PAUSE_MINUTES: i64 = 60;
/// Verify output kept for the retry prompt / notes (tail, in chars).
pub const MAX_FAILURE_CHARS: usize = 4000;

/// The `worklist:` block of a schedule.yaml job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorklistSpec {
    /// The list file (JSON). Relative paths are resolved against the cron
    /// root (the directory holding schedule.yaml).
    pub file: String,
    /// Local (Taipei) `HH:MM` to stop at — the first such time after the run
    /// starts. Absent → [`DEFAULT_DEADLINE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
    /// Re-dispatches after a failed verify before the item is `blocked`.
    /// Absent → [`DEFAULT_MAX_RETRIES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    /// Working directory for the verify commands. Absent → the list file's
    /// directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
}

impl WorklistSpec {
    /// The list file as an absolute path.
    pub fn file_path(&self, cron_root: &Path) -> PathBuf {
        let p = PathBuf::from(&self.file);
        if p.is_absolute() { p } else { cron_root.join(p) }
    }

    /// Where verify commands run.
    pub fn verify_dir(&self, cron_root: &Path) -> PathBuf {
        match &self.workdir {
            Some(d) => PathBuf::from(d),
            None => self
                .file_path(cron_root)
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| cron_root.to_path_buf()),
        }
    }

    /// The stop time as written, validated.
    pub fn deadline_time(&self) -> Result<NaiveTime, String> {
        let raw = self.deadline.as_deref().unwrap_or(DEFAULT_DEADLINE);
        NaiveTime::parse_from_str(raw.trim(), "%H:%M")
            .map_err(|_| format!("worklist deadline {raw:?} is not HH:MM"))
    }

    /// Retries, defaulted.
    pub fn retries(&self) -> u32 {
        self.max_retries.unwrap_or(DEFAULT_MAX_RETRIES)
    }
}

/// Where an item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemStatus {
    /// Not started.
    Todo,
    /// Being worked on (a restart resumes it).
    Running,
    /// Verify passed.
    Done,
    /// Given up on — spec unclear (the model said so) or verify kept failing.
    Blocked,
}

impl ItemStatus {
    /// Chinese label for the report.
    pub fn label(self) -> &'static str {
        match self {
            ItemStatus::Todo => "沒做",
            ItemStatus::Running => "做到一半",
            ItemStatus::Done => "完成",
            ItemStatus::Blocked => "卡住",
        }
    }
}

/// One thing to build.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkItem {
    /// Short handle (`"6"`, `"trace"`).
    pub id: String,
    /// One line.
    pub title: String,
    /// What to build — handed to the model verbatim.
    pub spec: String,
    /// 輕／中／重 for the dispatch. Absent → the agent's own model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<JobTier>,
    /// Shell command kage runs after the model is done; exit 0 = done. If its
    /// output contains a JSON object with `"pr"`, that becomes the item's PR.
    pub verify: String,
    /// See [`ItemStatus`].
    #[serde(default = "todo_status")]
    pub status: ItemStatus,
    /// Failed verifies so far.
    #[serde(default)]
    pub attempts: u32,
    /// PR number once verify reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// Model notes (`[KAGE_WORK_NOTE]`) and kage's own notes, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

fn todo_status() -> ItemStatus {
    ItemStatus::Todo
}

/// Why a run stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// Nothing left to do.
    Finished,
    /// Reached the deadline.
    Deadline,
    /// Two dispatch errors in a row.
    DispatchErrors,
    /// Quota would not reset before the deadline.
    Quota,
}

impl StopReason {
    /// Chinese line for the report.
    pub fn label(self) -> &'static str {
        match self {
            StopReason::Finished => "清單做完了",
            StopReason::Deadline => "到截止時間",
            StopReason::DispatchErrors => "連兩次叫不動模型（額度或被中斷）",
            StopReason::Quota => "額度快用完，截止前不會重置",
        }
    }
}

/// kage's bookkeeping for the current run, kept in the list file so a restart
/// knows the deadline and whether the report already went out.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RunState {
    /// When the current run started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    /// How the run started, retained if the driver resumes after restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<super::runs::RunTrigger>,
    /// When it must stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<DateTime<Utc>>,
    /// When it stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    /// Why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    /// The report was posted.
    #[serde(default)]
    pub reported: bool,
    /// Quota pauses, for the report (`"12:40 起等 5h 重置到 14:00"`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pauses: Vec<String>,
}

/// The list file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WorklistFile {
    /// In order.
    pub items: Vec<WorkItem>,
    /// See [`RunState`].
    #[serde(default)]
    pub run: RunState,
}

impl WorklistFile {
    /// Read and parse.
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))
    }

    /// Write atomically (temp file + rename), so a kill mid-write never leaves
    /// half a list.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, body + "\n").map_err(|e| format!("write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
    }

    /// The item to work on: a `running` one first (resume), else the first
    /// `todo`.
    pub fn next_item(&self) -> Option<usize> {
        self.items
            .iter()
            .position(|i| i.status == ItemStatus::Running)
            .or_else(|| self.items.iter().position(|i| i.status == ItemStatus::Todo))
    }

    /// A restart should pick this list up: something was mid-flight, or the
    /// run ended and the report has not gone out.
    pub fn needs_resume(&self) -> bool {
        self.items.iter().any(|i| i.status == ItemStatus::Running)
            || (self.run.finished_at.is_some() && !self.run.reported)
    }
}

/// What the model asked for in its reply.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplyDirectives {
    /// `[KAGE_WORK_NOTE: …]` lines.
    pub notes: Vec<String>,
    /// `[KAGE_WORK_BLOCKED: 原因]` — the first one wins.
    pub blocked: Option<String>,
}

/// Note marker the model may use.
pub const NOTE_MARKER: &str = "KAGE_WORK_NOTE";
/// Blocked marker the model may use.
pub const BLOCKED_MARKER: &str = "KAGE_WORK_BLOCKED";

/// Pull the two markers out of a reply. Only a marker standing on its own
/// line counts — quoting one inside a sentence does nothing.
pub fn parse_directives(reply: &str) -> ReplyDirectives {
    let mut out = ReplyDirectives::default();
    for line in reply.lines() {
        let t = line.trim();
        let Some(inner) = t.strip_prefix('[').and_then(|r| r.strip_suffix(']')) else {
            continue;
        };
        let Some((name, body)) = inner.split_once(':') else {
            continue;
        };
        let body = body.trim();
        if body.is_empty() {
            continue;
        }
        match name.trim() {
            NOTE_MARKER => out.notes.push(body.to_string()),
            BLOCKED_MARKER if out.blocked.is_none() => out.blocked = Some(body.to_string()),
            _ => {}
        }
    }
    out
}

/// PR number from verify output: the last line that parses as a JSON object
/// with a numeric `pr`.
pub fn pr_from_verify(output: &str) -> Option<u64> {
    output.lines().rev().find_map(|l| {
        let v: serde_json::Value = serde_json::from_str(l.trim()).ok()?;
        v.get("pr")?.as_u64()
    })
}

/// Keep the tail of a long output on a char boundary.
pub fn tail_chars(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let tail: String = s.chars().skip(n - max).collect();
    format!("…（前略）\n{tail}")
}

/// The prompt for one dispatch of an item. `failure` is the previous verify
/// output when this is a retry.
pub fn item_prompt(
    job_name: &str,
    item: &WorkItem,
    retry: u32,
    max_retries: u32,
    failure: Option<&str>,
) -> String {
    let mut s = format!(
        "[工作清單「{job_name}」第 {id} 項：{title}]\n\
         這是 kage 驅動的工作清單，不在對話 thread 中執行；你的回覆不會貼到群組。\n\
         只做這一項，做完就結束這個回合。kage 會自己跑驗證指令判斷有沒有完成，\
         你不用排下一棒、不用改清單檔、不用回報群組。\n\
         驗證指令（kage 會在你結束後執行，離開碼 0 才算完成）：\n{verify}\n\n\
         規格：\n{spec}\n",
        id = item.id,
        title = item.title,
        verify = item.verify,
        spec = item.spec,
    );
    if !item.notes.is_empty() {
        s.push_str("\n先前的筆記：\n");
        for n in &item.notes {
            s.push_str("- ");
            s.push_str(n);
            s.push('\n');
        }
    }
    if let Some(f) = failure {
        s.push_str(&format!(
            "\n這是第 {retry}／{max_retries} 次重做：上一次驗證沒過，輸出如下。先修好再結束。\n{f}\n"
        ));
    }
    s.push_str(&format!(
        "\n要留話給 owner（要他決定的事、偏離規格的地方），回覆裡單獨一行寫 \
         `[{NOTE_MARKER}: 內容]`。規格不清、要 owner 決定才能做 → 不要猜，單獨一行寫 \
         `[{BLOCKED_MARKER}: 原因]`，kage 會跳下一項。\n"
    ));
    s
}

/// The first `deadline` local time strictly after `start`.
pub fn deadline_after(start: DateTime<Utc>, deadline: NaiveTime) -> DateTime<Utc> {
    let tz = taipei_offset();
    let local = start.with_timezone(&tz);
    let today = local.date_naive().and_time(deadline);
    let at = tz.from_local_datetime(&today).single().expect("fixed offset is unambiguous");
    let at = if at > local { at } else { at + Duration::days(1) };
    at.with_timezone(&Utc)
}

/// When a report finished at `now` may be posted: immediately, unless it is
/// 00:00–07:00 in Taipei — then 07:00.
pub fn report_time(now: DateTime<Utc>) -> DateTime<Utc> {
    let tz = taipei_offset();
    let local = now.with_timezone(&tz);
    let seven = NaiveTime::from_hms_opt(7, 0, 0).expect("valid");
    if local.time() < seven {
        let at = local.date_naive().and_time(seven);
        tz.from_local_datetime(&at).single().expect("fixed").with_timezone(&Utc)
    } else {
        now
    }
}

/// What the quota cache says about starting another item.
#[derive(Debug, Clone, PartialEq)]
pub enum QuotaGate {
    /// Go ahead (including "we have no figures").
    Go,
    /// Wait until `until`; `why` goes into the report.
    Pause {
        /// Resume time.
        until: DateTime<Utc>,
        /// e.g. `5h 剩 8%`.
        why: String,
    },
}

/// Decide from the last quota snapshot. No snapshot → go (unknown is not a
/// reason to stop; the report says the guard had nothing to read).
pub fn quota_gate(snapshot: Option<&QuotaSnapshot>, now: DateTime<Utc>) -> QuotaGate {
    let Some(snap) = snapshot else {
        return QuotaGate::Go;
    };
    let mut until: Option<DateTime<Utc>> = None;
    let mut why = Vec::new();
    for w in &snap.windows {
        let floor = match w.label.as_str() {
            "5h" => FIVE_HOUR_FLOOR,
            "週" => WEEKLY_FLOOR,
            _ => continue,
        };
        if w.remaining_percent > floor {
            continue;
        }
        let reset = w
            .resets_at
            .and_then(|t| DateTime::from_timestamp(t, 0))
            .filter(|t| *t > now)
            .unwrap_or_else(|| now + Duration::minutes(UNKNOWN_RESET_PAUSE_MINUTES));
        until = Some(until.map_or(reset, |u| u.max(reset)));
        why.push(format!("{} 剩 {:.0}%", w.label, w.remaining_percent));
    }
    match until {
        Some(until) => QuotaGate::Pause { until, why: why.join("、") },
        None => QuotaGate::Go,
    }
}

/// Result of running an item's verify command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyResult {
    /// Exit code; `None` = killed / timed out / could not start.
    pub exit: Option<i32>,
    /// stdout + stderr.
    pub output: String,
}

/// Everything the driver needs from the outside world.
#[async_trait]
pub trait WorklistEnv: Send + Sync {
    /// One ephemeral model turn for `item`. `Err` = the turn did not happen
    /// (quota, killed, network) — not "the model did a bad job".
    async fn dispatch(&self, item: &WorkItem, prompt: &str) -> Result<String, String>;
    /// Run `item.verify`.
    async fn verify(&self, item: &WorkItem) -> VerifyResult;
    /// Last quota snapshot for the agent's vendor.
    fn quota(&self) -> Option<QuotaSnapshot>;
    /// Now.
    fn now(&self) -> DateTime<Utc>;
    /// Trigger source for a new worklist run.
    fn trigger(&self) -> super::runs::RunTrigger;
    /// Sleep until `t` (returns at once when `t` is past).
    async fn sleep_until(&self, t: DateTime<Utc>);
    /// Post the report; `true` once it is out.
    async fn send_report(&self, text: &str) -> bool;
}

/// Template report — kage writes it, not a model.
pub fn render_report(job_name: &str, file: &WorklistFile) -> String {
    let tz = taipei_offset();
    let fmt = |t: Option<DateTime<Utc>>| {
        t.map(|t| t.with_timezone(&tz).format("%m/%d %H:%M").to_string())
            .unwrap_or_else(|| "?".to_string())
    };
    let done = file.items.iter().filter(|i| i.status == ItemStatus::Done).count();
    let mut s = format!(
        "📋 工作清單「{job_name}」：{done}／{total} 項完成\n{start} → {end}，{why}\n",
        total = file.items.len(),
        start = fmt(file.run.started_at),
        end = fmt(file.run.finished_at),
        why = file.run.stop_reason.map(StopReason::label).unwrap_or("?"),
    );
    for item in &file.items {
        s.push_str(&format!("\n{} {}：{}", item.id, item.title, item.status.label()));
        if let Some(pr) = item.pr {
            s.push_str(&format!("，PR #{pr}"));
        }
        if item.attempts > 0 {
            s.push_str(&format!("（驗證沒過 {} 次）", item.attempts));
        }
        for n in &item.notes {
            s.push_str("\n  · ");
            s.push_str(n);
        }
    }
    if !file.run.pauses.is_empty() {
        s.push_str("\n\n額度暫停：");
        s.push_str(&file.run.pauses.join("；"));
    }
    s.push_str("\n\nPR 都開到 develop、沒有合併也沒有部署。");
    s
}

/// What a run did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunSummary {
    /// Why it stopped (`None` = the file could not be read/written).
    pub stop: Option<StopReason>,
    /// Report posted this time.
    pub reported: bool,
    /// File problems, if any.
    pub error: Option<String>,
    /// When the run began.
    pub started_at: Option<DateTime<Utc>>,
    /// When the list stopped, before waiting to report.
    pub finished_at: Option<DateTime<Utc>>,
    /// Source of the original run when known.
    pub trigger: Option<super::runs::RunTrigger>,
    /// Whether any item exhausted its retries or was blocked.
    pub blocked_items: bool,
}

fn hhmm(t: DateTime<Utc>) -> String {
    t.with_timezone(&taipei_offset()).format("%H:%M").to_string()
}

/// Drive the list at `path` to a stop, then post the report. Safe to call on
/// a list that is mid-run (resumes) or finished-but-unreported (only reports).
pub async fn run_worklist(
    job_name: &str,
    path: &Path,
    spec: &WorklistSpec,
    env: &dyn WorklistEnv,
) -> RunSummary {
    let fail = |e: String| RunSummary { error: Some(e), ..RunSummary::default() };
    let mut file = match WorklistFile::load(path) {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    let deadline_time = match spec.deadline_time() {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    let max_retries = spec.retries();

    let resuming = file.items.iter().any(|i| i.status == ItemStatus::Running);
    let unreported = file.run.finished_at.is_some() && !file.run.reported;
    if !unreported {
        if !resuming || file.run.deadline.is_none() {
            // A fresh run (or a resume with no recorded deadline): new clock.
            let now = env.now();
            file.run = RunState {
                started_at: Some(now),
                trigger: Some(env.trigger()),
                deadline: Some(deadline_after(now, deadline_time)),
                ..RunState::default()
            };
        }
        if let Err(e) = file.save(path) {
            return fail(e);
        }
        let stop = drive(job_name, path, &mut file, max_retries, env).await;
        file.run.finished_at = Some(env.now());
        file.run.stop_reason = Some(stop);
        if let Err(e) = file.save(path) {
            return fail(e);
        }
    }

    env.sleep_until(report_time(env.now())).await;
    let reported = env.send_report(&render_report(job_name, &file)).await;
    file.run.reported = reported;
    let saved = file.save(path);
    RunSummary {
        stop: file.run.stop_reason,
        reported,
        error: saved.err(),
        started_at: file.run.started_at,
        finished_at: file.run.finished_at,
        trigger: file.run.trigger,
        blocked_items: file.items.iter().any(|item| item.status == ItemStatus::Blocked),
    }
}

/// The loop itself. Saves after every state change.
async fn drive(
    job_name: &str,
    path: &Path,
    file: &mut WorklistFile,
    max_retries: u32,
    env: &dyn WorklistEnv,
) -> StopReason {
    let deadline = file.run.deadline.expect("set before drive");
    let save = |f: &WorklistFile| {
        if let Err(e) = f.save(path) {
            tracing::error!(target: "kage::cron", job = job_name, "worklist save failed: {e}");
        }
    };
    let mut errors_in_a_row = 0u32;
    // Verify output of the last failed attempt of the current item.
    let mut last_failure: Option<String> = None;
    loop {
        if env.now() >= deadline {
            return StopReason::Deadline;
        }
        let Some(idx) = file.next_item() else {
            return StopReason::Finished;
        };

        if let QuotaGate::Pause { until, why } = quota_gate(env.quota().as_ref(), env.now()) {
            if until >= deadline {
                file.run.pauses.push(format!("{} {why}，截止前不會重置，停", hhmm(env.now())));
                save(file);
                return StopReason::Quota;
            }
            file.run.pauses.push(format!("{} {why}，等到 {}", hhmm(env.now()), hhmm(until)));
            save(file);
            env.sleep_until(until).await;
            continue;
        }

        if file.items[idx].status != ItemStatus::Running {
            file.items[idx].status = ItemStatus::Running;
            last_failure = None;
            save(file);
        }

        let item = file.items[idx].clone();
        let retry = item.attempts;
        let prompt = item_prompt(job_name, &item, retry, max_retries, last_failure.as_deref());
        let reply = match env.dispatch(&item, &prompt).await {
            Ok(text) => {
                errors_in_a_row = 0;
                text
            }
            Err(e) => {
                errors_in_a_row += 1;
                let head: String = e.chars().take(200).collect();
                file.items[idx].notes.push(format!("{} 派工失敗：{head}", hhmm(env.now())));
                save(file);
                if errors_in_a_row >= MAX_CONSECUTIVE_ERRORS {
                    return StopReason::DispatchErrors;
                }
                let retry_at = env.now() + Duration::minutes(ERROR_BACKOFF_MINUTES);
                if retry_at >= deadline {
                    return StopReason::Deadline;
                }
                env.sleep_until(retry_at).await;
                continue;
            }
        };

        let directives = parse_directives(&reply);
        file.items[idx].notes.extend(directives.notes);
        if let Some(why) = directives.blocked {
            file.items[idx].status = ItemStatus::Blocked;
            file.items[idx].notes.push(format!("模型判定規格不清：{why}"));
            save(file);
            continue;
        }
        save(file);

        let result = env.verify(&item).await;
        if result.exit == Some(0) {
            file.items[idx].status = ItemStatus::Done;
            file.items[idx].pr = pr_from_verify(&result.output);
            save(file);
            continue;
        }
        file.items[idx].attempts += 1;
        let failure = tail_chars(&result.output, MAX_FAILURE_CHARS);
        if file.items[idx].attempts > max_retries {
            file.items[idx].status = ItemStatus::Blocked;
            let code = result.exit.map_or("被中斷".to_string(), |c| format!("離開碼 {c}"));
            let n = file.items[idx].attempts;
            file.items[idx].notes.push(format!("驗證 {n} 次沒過（最後一次 {code}）"));
        }
        last_failure = Some(failure);
        save(file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::quota::QuotaWindow;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn item(id: &str) -> WorkItem {
        WorkItem {
            id: id.into(),
            title: format!("第{id}項"),
            spec: format!("做 {id}"),
            tier: None,
            verify: format!("verify {id}"),
            status: ItemStatus::Todo,
            attempts: 0,
            pr: None,
            notes: vec![],
        }
    }

    fn spec() -> WorklistSpec {
        WorklistSpec { file: "list.json".into(), deadline: None, max_retries: None, workdir: None }
    }

    /// Scripted world: dispatch replies and verify results are popped in
    /// order; the clock moves only by sleeping or by `dispatch_cost`.
    struct Fake {
        now: Mutex<DateTime<Utc>>,
        replies: Mutex<VecDeque<Result<String, String>>>,
        verifies: Mutex<VecDeque<VerifyResult>>,
        quota: Mutex<VecDeque<Option<QuotaSnapshot>>>,
        dispatch_cost: Duration,
        prompts: Mutex<Vec<String>>,
        verified: Mutex<Vec<String>>,
        sleeps: Mutex<Vec<DateTime<Utc>>>,
        reports: Mutex<Vec<(DateTime<Utc>, String)>>,
    }

    impl Fake {
        fn new(now: &str) -> Self {
            Fake {
                now: Mutex::new(at(now)),
                replies: Mutex::new(VecDeque::new()),
                verifies: Mutex::new(VecDeque::new()),
                quota: Mutex::new(VecDeque::new()),
                dispatch_cost: Duration::minutes(10),
                prompts: Mutex::new(vec![]),
                verified: Mutex::new(vec![]),
                sleeps: Mutex::new(vec![]),
                reports: Mutex::new(vec![]),
            }
        }
        fn reply(self, r: Result<&str, &str>) -> Self {
            self.replies.lock().unwrap().push_back(r.map(String::from).map_err(String::from));
            self
        }
        fn verify(self, exit: Option<i32>, out: &str) -> Self {
            self.verifies.lock().unwrap().push_back(VerifyResult { exit, output: out.into() });
            self
        }
        fn quota(self, q: Option<QuotaSnapshot>) -> Self {
            self.quota.lock().unwrap().push_back(q);
            self
        }
    }

    #[async_trait]
    impl WorklistEnv for Fake {
        async fn dispatch(&self, _item: &WorkItem, prompt: &str) -> Result<String, String> {
            self.prompts.lock().unwrap().push(prompt.to_string());
            *self.now.lock().unwrap() += self.dispatch_cost;
            self.replies.lock().unwrap().pop_front().unwrap_or(Ok("做完了".into()))
        }
        async fn verify(&self, item: &WorkItem) -> VerifyResult {
            self.verified.lock().unwrap().push(item.id.clone());
            self.verifies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(VerifyResult { exit: Some(0), output: String::new() })
        }
        fn quota(&self) -> Option<QuotaSnapshot> {
            self.quota.lock().unwrap().pop_front().flatten()
        }
        fn now(&self) -> DateTime<Utc> {
            *self.now.lock().unwrap()
        }
        fn trigger(&self) -> super::super::runs::RunTrigger {
            super::super::runs::RunTrigger::Scheduled
        }
        async fn sleep_until(&self, t: DateTime<Utc>) {
            let mut now = self.now.lock().unwrap();
            if t > *now {
                self.sleeps.lock().unwrap().push(t);
                *now = t;
            }
        }
        async fn send_report(&self, text: &str) -> bool {
            let now = *self.now.lock().unwrap();
            self.reports.lock().unwrap().push((now, text.to_string()));
            true
        }
    }

    fn write_list(dir: &Path, items: Vec<WorkItem>) -> PathBuf {
        let p = dir.join("list.json");
        WorklistFile { items, run: RunState::default() }.save(&p).unwrap();
        p
    }

    // 11:00 台北 = 03:00Z
    const DAY: &str = "2026-10-25T03:00:00Z";

    #[tokio::test]
    async fn every_item_runs_and_verify_decides_done() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_list(dir.path(), vec![item("1"), item("2")]);
        let env = Fake::new(DAY).verify(Some(0), "{\"ok\":true,\"pr\":330}");
        let sum = run_worklist("夜班", &p, &spec(), &env).await;
        assert_eq!(sum.stop, Some(StopReason::Finished));
        let f = WorklistFile::load(&p).unwrap();
        assert_eq!(f.items[0].status, ItemStatus::Done);
        assert_eq!(f.items[0].pr, Some(330));
        assert_eq!(f.items[1].status, ItemStatus::Done);
        assert_eq!(*env.verified.lock().unwrap(), vec!["1", "2"]);
        assert!(f.run.reported);
        assert_eq!(env.reports.lock().unwrap().len(), 1, "只發一則");
    }

    #[tokio::test]
    async fn a_fresh_run_records_its_start_and_the_report_shows_it() {
        // #324 cargo-mutants missed：拿掉 started_at 沒有測試會紅。
        let dir = tempfile::tempdir().unwrap();
        let p = write_list(dir.path(), vec![item("1")]);
        let env = Fake::new(DAY);
        run_worklist("夜班", &p, &spec(), &env).await;
        let f = WorklistFile::load(&p).unwrap();
        assert_eq!(f.run.started_at, Some(at(DAY)), "開跑時間記在清單檔");
        let reports = env.reports.lock().unwrap();
        assert!(reports[0].1.contains("10/25 11:00 →"), "早報寫出開始時間：{}", reports[0].1);
    }

    #[tokio::test]
    async fn a_reply_without_a_passing_verify_is_not_done() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_list(dir.path(), vec![item("1")]);
        let env = Fake::new(DAY)
            .verify(Some(1), "test failed: foo")
            .verify(Some(1), "still")
            .verify(Some(1), "nope");
        run_worklist("夜班", &p, &spec(), &env).await;
        let f = WorklistFile::load(&p).unwrap();
        assert_eq!(f.items[0].status, ItemStatus::Blocked);
        assert_eq!(f.items[0].attempts, 3);
        assert_eq!(env.prompts.lock().unwrap().len(), 3, "原本一次＋重派兩次");
    }

    #[tokio::test]
    async fn a_failed_verify_goes_back_to_the_model_with_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_list(dir.path(), vec![item("1")]);
        let env = Fake::new(DAY).verify(Some(101), "assertion `left == right` failed").verify(Some(0), "");
        run_worklist("夜班", &p, &spec(), &env).await;
        let prompts = env.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert!(!prompts[0].contains("assertion"));
        assert!(prompts[1].contains("assertion `left == right` failed"), "{}", prompts[1]);
        assert!(prompts[1].contains("第 1／2 次重做"), "{}", prompts[1]);
        assert_eq!(WorklistFile::load(&p).unwrap().items[0].status, ItemStatus::Done);
    }

    #[tokio::test]
    async fn the_next_item_starts_right_after_the_last_one_is_done() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_list(dir.path(), vec![item("1"), item("2")]);
        let env = Fake::new(DAY);
        run_worklist("夜班", &p, &spec(), &env).await;
        assert!(env.sleeps.lock().unwrap().is_empty(), "做完一項不等，立刻接下一項");
    }

    #[tokio::test]
    async fn the_model_can_block_an_unclear_item_and_the_list_moves_on() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_list(dir.path(), vec![item("1"), item("2")]);
        let env = Fake::new(DAY)
            .reply(Ok("看了一下\n[KAGE_WORK_BLOCKED: 規格沒說要不要 sudo]\n"))
            .reply(Ok("ok\n[KAGE_WORK_NOTE: 偏離：沒改 X]"));
        run_worklist("夜班", &p, &spec(), &env).await;
        let f = WorklistFile::load(&p).unwrap();
        assert_eq!(f.items[0].status, ItemStatus::Blocked);
        assert!(f.items[0].notes.iter().any(|n| n.contains("規格沒說要不要 sudo")));
        assert_eq!(*env.verified.lock().unwrap(), vec!["2"], "blocked 的不跑驗證");
        assert_eq!(f.items[1].status, ItemStatus::Done);
        assert_eq!(f.items[1].notes, vec!["偏離：沒改 X".to_string()]);
    }

    #[tokio::test]
    async fn a_dispatch_error_backs_off_an_hour_and_two_in_a_row_stop() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_list(dir.path(), vec![item("1")]);
        let env = Fake::new(DAY).reply(Err("usage limit")).reply(Err("usage limit"));
        let sum = run_worklist("夜班", &p, &spec(), &env).await;
        assert_eq!(sum.stop, Some(StopReason::DispatchErrors));
        let sleeps = env.sleeps.lock().unwrap();
        assert_eq!(sleeps[0], at(DAY) + Duration::minutes(10 + 60), "退避 60 分");
        assert_eq!(env.prompts.lock().unwrap().len(), 2);
        let f = WorklistFile::load(&p).unwrap();
        assert_eq!(f.items[0].status, ItemStatus::Running, "沒做完的保持 running，下次接續");
        assert_eq!(f.items[0].attempts, 0, "派工失敗不算驗證失敗");
    }

    #[tokio::test]
    async fn one_error_then_success_keeps_going() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_list(dir.path(), vec![item("1"), item("2")]);
        let env = Fake::new(DAY).reply(Err("killed")).reply(Ok("ok")).reply(Err("again")).reply(Ok("ok"));
        let sum = run_worklist("夜班", &p, &spec(), &env).await;
        assert_eq!(sum.stop, Some(StopReason::Finished), "不連續的錯不停");
    }

    #[tokio::test]
    async fn the_deadline_stops_the_run() {
        // 06:30 台北開始，預設 07:00 截止；每次派工 40 分 → 做完第一項就過截止。
        let dir = tempfile::tempdir().unwrap();
        let p = write_list(dir.path(), vec![item("1"), item("2")]);
        let mut env = Fake::new("2026-10-25T22:30:00Z");
        env.dispatch_cost = Duration::minutes(40);
        let sum = run_worklist("夜班", &p, &spec(), &env).await;
        assert_eq!(sum.stop, Some(StopReason::Deadline));
        let f = WorklistFile::load(&p).unwrap();
        assert_eq!(f.items[0].status, ItemStatus::Done);
        assert_eq!(f.items[1].status, ItemStatus::Todo);
    }

    #[tokio::test]
    async fn the_report_waits_for_seven_when_the_run_ends_at_night() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_list(dir.path(), vec![item("1")]);
        let env = Fake::new("2026-10-25T17:00:00Z"); // 01:00 台北
        run_worklist("夜班", &p, &spec(), &env).await;
        let reports = env.reports.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].0, at("2026-10-25T23:00:00Z"), "07:00 台北才發");
    }

    fn snap(five: f32, week: f32, reset: i64) -> QuotaSnapshot {
        QuotaSnapshot {
            windows: vec![
                QuotaWindow { label: "5h".into(), remaining_percent: five, resets_at: Some(reset) },
                QuotaWindow { label: "週".into(), remaining_percent: week, resets_at: Some(reset + 86400) },
            ],
        }
    }

    #[test]
    fn quota_gate_thresholds() {
        let now = at(DAY);
        let reset = (now + Duration::hours(2)).timestamp();
        assert_eq!(quota_gate(None, now), QuotaGate::Go);
        assert_eq!(quota_gate(Some(&snap(11.0, 21.0, reset)), now), QuotaGate::Go);
        match quota_gate(Some(&snap(10.0, 50.0, reset)), now) {
            QuotaGate::Pause { until, why } => {
                assert_eq!(until, now + Duration::hours(2));
                assert!(why.contains("5h 剩 10%"), "{why}");
            }
            g => panic!("5h 用了 90% 要停：{g:?}"),
        }
        match quota_gate(Some(&snap(50.0, 20.0, reset)), now) {
            QuotaGate::Pause { until, .. } => assert_eq!(until, now + Duration::hours(26)),
            g => panic!("週用了 80% 要停：{g:?}"),
        }
        let no_reset = QuotaSnapshot {
            windows: vec![QuotaWindow { label: "5h".into(), remaining_percent: 1.0, resets_at: None }],
        };
        assert_eq!(
            quota_gate(Some(&no_reset), now),
            QuotaGate::Pause { until: now + Duration::minutes(60), why: "5h 剩 1%".into() }
        );
    }

    #[tokio::test]
    async fn low_quota_pauses_until_the_reset_before_the_next_item() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_list(dir.path(), vec![item("1")]);
        let reset = at(DAY) + Duration::hours(2);
        let env = Fake::new(DAY).quota(Some(snap(5.0, 60.0, reset.timestamp())));
        run_worklist("夜班", &p, &spec(), &env).await;
        assert_eq!(env.sleeps.lock().unwrap()[0], reset);
        let prompts = env.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1, "重置後才派工");
        let f = WorklistFile::load(&p).unwrap();
        assert!(f.run.pauses[0].contains("5h 剩 5%"), "{:?}", f.run.pauses);
        assert_eq!(f.items[0].status, ItemStatus::Done);
    }

    #[tokio::test]
    async fn quota_that_resets_after_the_deadline_stops() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_list(dir.path(), vec![item("1")]);
        let reset = at(DAY) + Duration::days(3);
        let env = Fake::new(DAY).quota(Some(snap(60.0, 5.0, reset.timestamp() - 86400)));
        let sum = run_worklist("夜班", &p, &spec(), &env).await;
        assert_eq!(sum.stop, Some(StopReason::Quota));
        assert!(env.prompts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_restart_resumes_the_running_item_with_its_attempts_and_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = item("1");
        a.status = ItemStatus::Done;
        let mut b = item("2");
        b.status = ItemStatus::Running;
        b.attempts = 1;
        let p = dir.path().join("list.json");
        let deadline = at("2026-10-25T23:00:00Z");
        WorklistFile {
            items: vec![a, b, item("3")],
            run: RunState {
                started_at: Some(at("2026-10-25T15:00:00Z")),
                deadline: Some(deadline),
                ..RunState::default()
            },
        }
        .save(&p)
        .unwrap();
        assert!(WorklistFile::load(&p).unwrap().needs_resume());
        let env = Fake::new("2026-10-25T18:00:00Z").verify(Some(1), "x").verify(Some(1), "y");
        run_worklist("夜班", &p, &spec(), &env).await;
        let f = WorklistFile::load(&p).unwrap();
        assert_eq!(f.run.deadline, Some(deadline), "重啟不重算截止");
        assert_eq!(f.items[1].status, ItemStatus::Blocked, "帶著先前的 1 次失敗，再兩次就 blocked");
        assert_eq!(f.items[1].attempts, 3);
        assert_eq!(f.items[2].status, ItemStatus::Done);
        assert!(env.prompts.lock().unwrap()[0].contains("第 2 項"), "先接續做到一半的那項");
    }

    #[tokio::test]
    async fn a_finished_unreported_list_only_sends_the_report() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = item("1");
        a.status = ItemStatus::Done;
        let p = dir.path().join("list.json");
        WorklistFile {
            items: vec![a, item("2")],
            run: RunState {
                started_at: Some(at("2026-10-25T18:00:00Z")),
                trigger: Some(super::super::runs::RunTrigger::Manual),
                finished_at: Some(at("2026-10-25T20:00:00Z")),
                stop_reason: Some(StopReason::Deadline),
                ..RunState::default()
            },
        }
        .save(&p)
        .unwrap();
        assert!(WorklistFile::load(&p).unwrap().needs_resume());
        let env = Fake::new("2026-10-25T23:30:00Z");
        let summary = run_worklist("夜班", &p, &spec(), &env).await;
        assert_eq!(summary.trigger, Some(super::super::runs::RunTrigger::Manual));
        assert_eq!(summary.started_at, Some(at("2026-10-25T18:00:00Z")));
        assert!(env.prompts.lock().unwrap().is_empty(), "已結束的不重跑");
        assert_eq!(env.reports.lock().unwrap().len(), 1);
        assert!(!WorklistFile::load(&p).unwrap().needs_resume());
    }

    #[test]
    fn directives_only_count_on_their_own_line() {
        let d = parse_directives(
            "我會用 [KAGE_WORK_BLOCKED: x] 這個標記\n[KAGE_WORK_NOTE: a]\n  [KAGE_WORK_NOTE: b]  \n[KAGE_WORK_NOTE: ]",
        );
        assert_eq!(d.notes, vec!["a", "b"]);
        assert_eq!(d.blocked, None);
    }

    #[test]
    fn pr_comes_from_the_verify_json() {
        assert_eq!(pr_from_verify("cargo ok\n{\"ok\":true,\"pr\":331,\"tests\":1962}\n"), Some(331));
        assert_eq!(pr_from_verify("{\"ok\":true}"), None);
        assert_eq!(pr_from_verify("no json"), None);
    }

    #[test]
    fn deadline_is_the_next_local_time() {
        let t = NaiveTime::from_hms_opt(7, 0, 0).unwrap();
        // 11:00 台北 → 明天 07:00
        assert_eq!(deadline_after(at(DAY), t), at("2026-10-25T23:00:00Z"));
        // 01:00 台北 → 當天 07:00
        assert_eq!(deadline_after(at("2026-10-25T17:00:00Z"), t), at("2026-10-25T23:00:00Z"));
    }

    #[test]
    fn spec_defaults_and_validation() {
        let s = spec();
        assert_eq!(s.retries(), 2);
        assert_eq!(s.deadline_time().unwrap(), NaiveTime::from_hms_opt(7, 0, 0).unwrap());
        let bad = WorklistSpec { deadline: Some("7點".into()), ..spec() };
        assert!(bad.deadline_time().is_err());
        assert_eq!(s.file_path(Path::new("/c")), PathBuf::from("/c/list.json"));
        assert_eq!(s.verify_dir(Path::new("/c")), PathBuf::from("/c"));
    }

    #[test]
    fn report_lists_every_item_with_pr_and_notes() {
        let mut a = item("1");
        a.status = ItemStatus::Done;
        a.pr = Some(330);
        let mut b = item("2");
        b.status = ItemStatus::Blocked;
        b.attempts = 3;
        b.notes = vec!["要他決定：sudo".into()];
        let f = WorklistFile {
            items: vec![a, b, item("3")],
            run: RunState { stop_reason: Some(StopReason::Deadline), ..RunState::default() },
        };
        let r = render_report("夜班", &f);
        assert!(r.contains("1／3 項完成"), "{r}");
        assert!(r.contains("PR #330"), "{r}");
        assert!(r.contains("2 第2項：卡住"), "{r}");
        assert!(r.contains("要他決定：sudo"), "{r}");
        assert!(r.contains("3 第3項：沒做"), "{r}");
        assert!(r.contains("到截止時間"), "{r}");
    }

    #[test]
    fn list_file_roundtrips_with_chinese_tier() {
        let raw = r#"{"items":[{"id":"6","title":"t","spec":"s","tier":"重","verify":"v"}]}"#;
        let f: WorklistFile = serde_json::from_str(raw).unwrap();
        assert_eq!(f.items[0].tier, Some(JobTier::Heavy));
        assert_eq!(f.items[0].status, ItemStatus::Todo);
        assert!(!f.needs_resume());
    }
}
