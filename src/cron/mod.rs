
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod ack;
mod credential_check;
pub mod disk_cleanup;
pub mod disk_watch;
pub mod lanes;
pub mod linked;
pub mod maintenance;
pub mod memory_sync;
pub mod pauses;
pub mod pipeline;
pub mod quiet;
pub mod ready;
pub mod runs;
pub mod render;
pub mod reply_language;
pub mod scheduler;
pub mod skill_audit;
mod stray_tokens;
mod tidy_metrics;
mod unpushed;
pub mod worklist;

pub use maintenance::MaintenanceSpec;
pub use pauses::{PauseEntry, PauseError, PauseStore};
pub use pipeline::{PipelineSpec, PipelineStage};
pub use worklist::WorklistSpec;
pub use scheduler::CronScheduler;

/// Taiwan timezone (UTC+8). All wall-clock fields in [`Schedule`] use
/// this offset so the operator can write `daily_at: "09:00"` and have
/// it mean local time without configuring a per-user tz.
pub fn taipei_offset() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).expect("8h fits in FixedOffset")
}

/// `(year, month)` one calendar month later, rolling the year at December.
fn next_month(year: i32, month: u32) -> (i32, u32) {
    if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    }
}

/// Number of days in `(year, month)` — computed as (first-of-next-month − 1).
/// Handles leap Februaries via the calendar, no hard-coded table.
fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = next_month(year, month);
    NaiveDate::from_ymd_opt(ny, nm, 1)
        .expect("first of month is always valid")
        .pred_opt()
        .expect("date before first-of-month exists within bot lifetime")
        .day()
}

/// The UTC instant at which a [`Schedule::MonthlyOn`] job fires in
/// `(year, month)`. Applies the short-month rule: a `day` past the month's
/// length is clamped to the month's last day (so a "31st" job still runs — a
/// day or two early — in February / 30-day months rather than skipping).
fn monthly_fire(year: i32, month: u32, day: u32, t: NaiveTime, tz: &FixedOffset) -> DateTime<Utc> {
    let eff_day = day.min(days_in_month(year, month));
    let date = NaiveDate::from_ymd_opt(year, month, eff_day).expect("clamped day is valid");
    tz.from_local_datetime(&date.and_time(t))
        .single()
        .expect("Asia/Taipei has no DST jumps")
        .with_timezone(&Utc)
}

pub fn parse_once_at(s: &str) -> Result<DateTime<Utc>, String> {
    // Full RFC3339 with offset wins first (keeps an explicit +08:00 exact).
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Utc));
    }
    // Otherwise a timezone-less local datetime, seconds optional.
    let naive = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M"))
        .map_err(|e| {
            format!("once_at must be RFC3339 (with +08:00) or YYYY-MM-DDTHH:MM in Taiwan time: {e}")
        })?;
    taipei_offset()
        .from_local_datetime(&naive)
        .single()
        .map(|dt| dt.with_timezone(&Utc))
        .ok_or_else(|| "once_at local time is ambiguous or invalid".to_string())
}

/// One scheduled job. Either `interval` or `daily_at` must be set;
/// having both is a config error caught at load time.
///
/// Two firing modes:
/// - `notify_only: false` (default): dispatch `prompt` to `agent` via LLM.
/// - `notify_only: true`: send `message` directly to `agent`'s forum thread,
///   no LLM involved. `agent` is used only for thread_id lookup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronJob {
    /// Stable numeric id, unique across all jobs. Assigned automatically at
    /// load time to any job that lacks one (`max(existing) + 1`, counting
    /// from 1) and written back to schedule.yaml, so operators can reference
    /// a job by a short, rename-safe handle (e.g. TG `⏭ 跳過 #2`). An
    /// explicit id is never reassigned; two jobs sharing an id is a load
    /// error. The one-time pause list keys on this id (see [`pauses`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u32>,
    /// Key in [`CronState`]. Renaming resets the schedule's last firing.
    pub name: String,
    /// When to fire. See [`Schedule`].
    pub schedule: Schedule,
    /// Target agent name (must match `config.yaml::agents[].name`).
    /// Used as dispatch target when `notify_only = false`, or as thread
    /// lookup when `notify_only = true`.
    #[serde(default)]
    pub agent: String,
    /// Verbatim prompt sent to the dispatcher. Required when
    /// `notify_only = false`; ignored when `notify_only = true`.
    #[serde(default)]
    pub prompt: String,
    /// When true, skip the LLM dispatcher and post `message` directly
    /// into the agent's forum thread via Bot API. No token cost.
    #[serde(default)]
    pub notify_only: bool,
    /// Fixed text to post when `notify_only = true`. Ignored otherwise.
    #[serde(default)]
    pub message: Option<String>,
    /// Optional ISO weekdays, where Monday = 1 and Sunday = 7.
    /// Empty means every day.
    #[serde(default)]
    pub weekdays: Vec<u32>,
    /// True = scheduler will fire this job. False = ignored (still kept
    /// in schedule.yaml so the operator can re-enable without re-typing
    /// the prompt).
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub created_by: Option<String>,
    /// Human-readable purpose — why this job was set up.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional per-job dispatcher override. When set together with
    /// [`CronJob::model`], the scheduler runs this job through a dedicated
    /// dispatcher of this kind instead of the shared router — useful for
    /// pinning a heavy weekly review to a specific vendor/model. Both fields
    /// must be set together; a lone `dispatcher` (or lone `model`) is ignored,
    /// except `model: same`, which stands alone (see [`CronJob::own_model`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatcher: Option<crate::config::DispatcherKind>,
    /// Optional per-job model override. See [`CronJob::dispatcher`] — the two
    /// are consumed as a pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional per-job effort tier (1..=5). Absent → the scheduler-wide
    /// default (L3). Lets a heavy job (market analysis) run at L5 while
    /// routine notifications stay cheap. Out-of-range values are ignored
    /// with a warning at fire time rather than failing the whole schedule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<crate::bot::job_tier::JobTier>,
    /// How many minutes one model turn of this job may run (`limit=` in the
    /// marker): the turn itself, each stage of a pipeline, each go at an item
    /// of a work list. Absent = [`crate::bot::job_limit::DEFAULT`]. Nightly
    /// maintenance has its own cap and does not read it.
    ///
    /// Kept exactly as written, whatever it is: a value kage cannot use
    /// (`5`, `3h`) must neither stop the rest of the schedule from loading nor
    /// disappear when kage rewrites the file. [`turn_limit`] reads it. Never
    /// serialized when absent, so a legacy schedule.yaml round-trips unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_minutes: Option<serde_yaml::Value>,
    /// Optional model for the HTML render turn (only meaningful with
    /// `render_html: true`). Absent → sonnet (rendering is mechanical
    /// formatting; cheap tier by default). Set e.g. `opus` to pin a heavier
    /// model for a specific report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_model: Option<String>,
    /// Nightly memory-maintenance block. When present this job is a
    /// *maintenance* job: the scheduler ignores `agent` / `prompt` /
    /// `notify_only` and instead runs [`maintenance::run_maintenance`]
    /// (log rotation + git sync + optional wake turn) across the target
    /// agents. Absent (the default) = a normal dispatch/notify job, so a
    /// legacy schedule.yaml parses unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maintenance: Option<MaintenanceSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<PipelineSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worklist: Option<WorklistSpec>,
    /// Set by the scheduler when a one-time ([`Schedule::OnceAt`]) job fires:
    /// the Taiwan-local RFC3339 timestamp of the fire. Its presence (together
    /// with `enabled = false`, also set at retire) marks the job as spent so it
    /// never re-fires — the job is kept in schedule.yaml as a record rather than
    /// deleted, so `/joblist` can show it as ⏸ 已完成. Absent (the default) on
    /// every other schedule kind, so a legacy schedule.yaml parses unchanged and
    /// the field never serializes for jobs that haven't fired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fired_at: Option<String>,
    /// When true, after the job's final text output is produced the scheduler
    /// asks sonnet to typeset it into a self-contained, Claude/Anthropic-styled
    /// HTML document and sends it as a TG attachment alongside the plain-text
    /// report (both land in the job's agent thread). Applies to dispatch +
    /// pipeline jobs; mutually exclusive with `notify_only` / `maintenance`
    /// (validated at load). Rendering is best-effort — any failure is warned +
    /// audited but never blocks the text report, which is always delivered.
    /// Absent (the default) never serializes, so a legacy schedule.yaml
    /// round-trips unchanged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub render_html: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked: Option<crate::calendar::EventLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ack: Option<ack::ReminderAck>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub picks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<Requester>,
    /// `wait=` conditions checked by kage before the turn opens (see
    /// [`ready`]): all must hold, else the job moves [`ready::RECHECK_AFTER`]
    /// later with no model turn. Empty for every other job and never
    /// serialized then, so a legacy schedule.yaml round-trips unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wait: Vec<ready::WaitCond>,
}

impl CronJob {
    /// Only recurring jobs that have a stable id can be tried on demand.
    pub fn run_now_id(&self) -> Option<u32> {
        self.id.filter(|_| self.fired_at.is_none() && !matches!(self.schedule, Schedule::OnceAt(_)))
    }

    /// What this job's own `dispatcher` + `model` ask for.
    pub fn own_model(&self) -> crate::bot::job_tier::OwnModel<'_> {
        crate::bot::job_tier::own_model(self.dispatcher, self.model.as_deref())
    }
}

/// The person a scheduled job is ultimately for — see [`CronJob::requested_by`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requester {
    /// Role key in `config.roles` (`owner`, `partner`, …) — what the boundary
    /// check compares against.
    pub role: String,
    pub name: String,
}

/// Role a scheduled turn acts with when nobody is on record as having asked
/// for it (system jobs from schedule.yaml, bookings made before
/// `requested_by` existed): the least-privileged reader of the topic it posts
/// in — whatever it fetches lands in front of every reader there. `owner` is
/// the most privileged role, so any other allowed role wins; a topic only the
/// owner reads acts as owner. A topic with no readers at all gets a role no
/// boundary allows, so nothing is fetched.
pub fn fallback_role(posting_agent: &crate::agents::LoadedAgent) -> String {
    let allowed = &posting_agent.boundary.allowed_roles;
    if let Some(r) = allowed.iter().find(|r| r.as_str() != "owner") {
        return r.clone();
    }
    if allowed.iter().any(|r| r == "owner") {
        return "owner".to_string();
    }
    "cron".to_string()
}

/// The role a scheduled `job` posting in `agent`'s topic acts with.
pub fn acting_role(job: &CronJob, agent: &crate::agents::LoadedAgent) -> String {
    match &job.requested_by {
        Some(r) => r.role.clone(),
        None => fallback_role(agent),
    }
}

/// One job's request for a dedicated (non-router) dispatcher, extracted from
/// [`CronJob::dispatcher`] + [`CronJob::model`]. Only jobs that set BOTH
/// fields, to something else than `model: same`, produce a spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobDispatcherSpec {
    /// [`CronJob::name`] — the scheduler keys per-job dispatchers by this.
    pub job_name: String,
    /// Which backend to build.
    pub dispatcher: crate::config::DispatcherKind,
    /// Model id passed to the backend as its `model_override`.
    pub model: String,
}

/// Scan `jobs` for per-job dispatcher overrides. A job qualifies only when it
/// sets BOTH `dispatcher` and `model` — a half-spec (exactly one of the two)
/// can't build a concrete dispatcher, so it's returned as a warning string and
/// the job falls back to the router. `model: same` is whole by itself; a
/// `dispatcher` written beside it is said to mean nothing. Pure + side-effect
/// free so main.rs can unit-test the validation without env/IO.
///
/// Returns `(specs, warnings)`; `specs` preserves job order.
pub fn plan_job_dispatchers(jobs: &[CronJob]) -> (Vec<JobDispatcherSpec>, Vec<String>) {
    use crate::bot::job_tier::OwnModel;
    let mut specs = Vec::new();
    let mut warnings = Vec::new();
    for job in jobs {
        match job.own_model() {
            OwnModel::Pinned(dispatcher, model) => specs.push(JobDispatcherSpec {
                job_name: job.name.clone(),
                dispatcher,
                model: model.to_string(),
            }),
            OwnModel::Same if job.dispatcher.is_some() => warnings.push(format!(
                "cron job {:?}: `model: same` runs on whatever the agent is on — \
                 its `dispatcher` is ignored",
                job.name
            )),
            OwnModel::Unset if job.dispatcher.is_some() || job.model.is_some() => warnings.push(format!(
                "cron job {:?}: `dispatcher` and `model` must BOTH be set for a \
                 per-job override — ignoring override, job falls back to the router",
                job.name
            )),
            OwnModel::Same | OwnModel::Unset => {}
        }
    }
    (specs, warnings)
}

/// Human label for the model a job will actually use — shown by `/joblist`
/// so the operator can see at a glance which model each schedule runs on.
/// `inherited_label` is the target agent's current model label (router-
/// resolved), used when the job carries no per-job override.
pub fn job_model_display(job: &CronJob, inherited_label: &str) -> String {
    use crate::bot::job_tier::{own_model, OwnModel};
    // Pipeline: show the chain of per-stage models (缺省顯示 agent 模型), e.g.
    // `pipeline: opus → gpt-5.6-sol → opus`.
    if let Some(pipeline) = &job.pipeline {
        let chain: Vec<String> = pipeline
            .stages
            .iter()
            .map(|s| match own_model(s.dispatcher, s.model.as_deref()) {
                OwnModel::Pinned(_, model) => model.to_string(),
                OwnModel::Same | OwnModel::Unset => inherited_label.to_string(),
            })
            .collect();
        return format!("pipeline: {}", chain.join(" → "));
    }
    if job.worklist.is_some() {
        return format!("工作清單（各項 tier · 繼承 {}）", job.agent);
    }
    if job.maintenance.is_some() {
        return "各 agent 自有模型".to_string();
    }
    if job.notify_only {
        return "無（純通知，不叫 LLM）".to_string();
    }
    let model = match job.own_model() {
        OwnModel::Pinned(d, m) => format!("{m}（job 指定 · {}）", crate::bot::vendor::Vendor::kind_label(d)),
        OwnModel::Same | OwnModel::Unset => format!("{inherited_label}（繼承 {}）", job.agent),
    };
    match job.effort {
        Some(e @ 1..=5) => format!("{model} · effort {e}"),
        _ => model,
    }
}

/// Effective effort for a normal dispatch job: the job's own tier when it is
/// a valid 1..=5, otherwise `default` (the scheduler-wide setting). Pure so
/// the fallback rules are unit-testable.
/// What a job's `tier:` changes at fire time, given the dispatcher kind the
/// agent is on now (`None` = could not tell → the tier changes nothing) and
/// what config.yaml says the tiers are.
///
/// Returns `(model override, effort override)`:
/// - model: `Some((kind, id))` only when the tier pins a model AND the job
///   names none of its own, neither a `dispatcher`+`model` pair nor
///   `model: same`. `None` = the agent's own model, or the job's pair;
/// - effort: `Some(level)` only when the tier has a level for this vendor AND
///   the job has no valid explicit `effort`.
///
/// Explicit fields win because they were written by a person for this one
/// job; the tier is the general wish.
pub fn tier_override(
    job: &CronJob,
    agent_kind: Option<crate::config::DispatcherKind>,
    settings: &crate::bot::job_tier::TierSettings,
) -> (
    Option<(crate::config::DispatcherKind, String)>,
    Option<crate::bot::effort::EffortLevel>,
) {
    use crate::bot::job_tier::OwnModel;
    use crate::bot::vendor::{TierEffort, TierModel, Vendor};
    let (Some(tier), Some(kind)) = (job.tier, agent_kind) else {
        return (None, None);
    };
    let plan = Vendor::tier_plan(kind, tier, settings);
    let model = match plan.model {
        TierModel::Pinned(id) if job.own_model() == OwnModel::Unset => Some((kind, id)),
        TierModel::Pinned(_) | TierModel::Keep => None,
    };
    let explicit_effort = job.effort.and_then(crate::bot::effort::EffortLevel::from_u8).is_some();
    let effort = match plan.effort {
        TierEffort::Level(level) if !explicit_effort => Some(level),
        TierEffort::Level(_) | TierEffort::NotApplicable(_) => None,
    };
    (model, effort)
}

/// The time limit this job was given, when it is one kage accepts and the job
/// has model turns it can hold: a plain reminder wakes nobody, and nightly
/// maintenance keeps to its own cap.
pub fn own_limit(job: &CronJob) -> Option<std::time::Duration> {
    if job.notify_only || job.maintenance.is_some() {
        return None;
    }
    job.limit_minutes.as_ref()?.as_u64().and_then(crate::bot::job_limit::accepted)
}

/// How long one model turn of `job` may run: its own limit, else the default
/// for scheduled turns. A `limit_minutes` kage cannot use is said in the log
/// and counts as absent.
pub fn turn_limit(job: &CronJob) -> std::time::Duration {
    use crate::bot::job_limit::{in_words, DEFAULT, MAX, MIN};
    let own = own_limit(job);
    if let (Some(written), None) = (&job.limit_minutes, own) {
        tracing::warn!(
            target: "kage::cron",
            job = job.name,
            ?written,
            "limit_minutes has to be a number of minutes from {} to {} — running with the default, {}",
            MIN.as_secs() / 60,
            MAX.as_secs() / 60,
            in_words(DEFAULT),
        );
    }
    own.unwrap_or(DEFAULT)
}

pub fn effective_effort(job: &CronJob, default: crate::bot::effort::EffortLevel) -> crate::bot::effort::EffortLevel {
    job.effort
        .and_then(crate::bot::effort::EffortLevel::from_u8)
        .unwrap_or(default)
}


fn default_enabled() -> bool {
    true
}

/// serde `skip_serializing_if` for a plain `bool` — keeps the default
/// `render_html: false` out of schedule.yaml so a legacy file round-trips
/// unchanged (mirrors `Option::is_none` for the optional fields).
fn is_false(b: &bool) -> bool {
    !*b
}

/// When a job fires. Mutually exclusive — load-time validation rejects
/// jobs that set both.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Schedule {
    /// Every N seconds. Useful for short-cycle reminders (every 30 min).
    /// Stored as seconds to keep the YAML grammar uniform — operators
    /// write `interval_seconds: 1800` for 30 min.
    IntervalSeconds(u64),
    /// Once per calendar day at `HH:MM` in Asia/Taipei. Fires at the
    /// next occurrence after `last_run` (or after process start when
    /// the job has never run).
    DailyAt(String),
    /// Once per month on `day` (1..=31) at `at` (`HH:MM`, Asia/Taipei —
    /// same convention as [`Schedule::DailyAt`]). YAML:
    /// `schedule: !monthly_on { day: 11, at: "04:30" }`.
    ///
    /// **Short-month rule**: when `day` exceeds the number of days in a given
    /// month (29/30/31 landing in February or a 30-day month), that month fires
    /// on its **last day** at the same time instead — we'd rather run a day or
    /// two early than skip the month entirely. Mutually exclusive with
    /// `weekdays` (a monthly job carrying `weekdays` is a load error).
    MonthlyOn {
        /// Day of month, 1..=31. Clamped to the month's last day when the
        /// month is shorter (see the short-month rule above).
        day: u32,
        /// Fire time `HH:MM` in Asia/Taipei.
        at: String,
    },
    OnceAt(String),
}

/// On-disk run history. Keyed by [`CronJob::name`]. Missing entry =
/// Marks a job as booked by an agent for itself (`[KAGE_SCHEDULE]`) rather than
/// written by the owner. Kept distinguishable so `/joblist`, `schedule.yaml` and
/// the per-agent cap can all tell the two apart at a glance.
pub const SELF_SCHEDULE_AUTHOR: &str = "self-scheduled";

/// What [`CronStore::apply_self_request`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfOutcome {
    /// A follow-up was booked.
    Booked,
    /// Refused: the agent is at the pending cap.
    OverCap,
    /// Job `#id` (`name`) was cancelled.
    Cancelled {
        /// The job number.
        id: u32,
        /// Its name, for the log.
        name: String,
    },
    /// Refused — a cancellation that is not allowed, or a booking whose
    /// `wait=job:#id` can never hold (an unknown number, or a recurring job);
    /// the reject says why.
    Refused(crate::bot::self_schedule::ScheduleReject),
}

pub fn format_self_pending(jobs: &[CronJob], agent: &str, exclude: Option<&str>) -> String {
    let tz = taipei_offset();
    let mut items: Vec<(String, String)> = jobs
        .iter()
        .filter(|j| {
            j.created_by.as_deref() == Some(SELF_SCHEDULE_AUTHOR)
                && j.agent == agent
                && j.enabled
                && j.fired_at.is_none()
                && Some(j.name.as_str()) != exclude
        })
        .filter_map(|j| {
            let id = j.id?;
            let when = match &j.schedule {
                Schedule::OnceAt(s) => parse_once_at(s)
                    .map(|t| t.with_timezone(&tz).format("%m/%d %H:%M").to_string())
                    .unwrap_or_else(|_| s.clone()),
                other => format!("{other:?}"),
            };
            let text = if j.notify_only {
                j.message.clone().unwrap_or_default()
            } else {
                j.prompt.clone()
            };
            let head: String = text.chars().take(20).collect();
            let more = if text.chars().count() > 20 { "…" } else { "" };
            Some((when.clone(), format!("#{id} {when}「{head}{more}」")))
        })
        .collect();
    if items.is_empty() {
        return String::new();
    }
    items.sort();
    let list: Vec<String> = items.into_iter().map(|(_, s)| s).collect();
    format!(
        "【你自己排的待觸發排程】{}。排錯或不需要了就單獨一行寫 [KAGE_UNSCHEDULE: id=<號>] 取消（只能取消自己排、還沒觸發的）。\n",
        list.join("；")
    )
}

static LIVE_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Remember the live `<data_dir>` so turn builders that hold no store
/// (the interactive pipeline) can still show an agent its pending jobs.
/// Set once at startup; later calls are ignored.
pub fn set_live_root(data_dir: &Path) {
    let _ = LIVE_ROOT.set(data_dir.join("cron"));
}

/// [`format_self_pending`] against the live schedule.yaml on disk — the
/// store persists every mutation, so the file is the current truth. Empty
/// when unset or unreadable: this is a hint, never a reason to fail a turn.
pub fn self_pending_line(agent: &str) -> String {
    let Some(root) = LIVE_ROOT.get() else { return String::new() };
    self_pending_line_at(root, agent)
}

/// [`self_pending_line`] for an explicit `cron/` dir (testable).
pub fn self_pending_line_at(cron_root: &Path, agent: &str) -> String {
    let Ok(raw) = std::fs::read_to_string(cron_root.join("schedule.yaml")) else {
        return String::new();
    };
    match serde_yaml::from_str::<ScheduleFile>(&raw) {
        Ok(file) => format_self_pending(&file.jobs, agent, None),
        Err(_) => String::new(),
    }
}

/// "never run" and the scheduler treats it as due now (for interval
/// jobs) or due at the next HH:MM (for daily jobs).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CronState {
    /// `job_name → last_run` (UTC).
    #[serde(default)]
    pub last_run: HashMap<String, DateTime<Utc>>,
    #[serde(default)]
    pub max_job_id: u32,
    /// One-off jobs kage has been holding back (`wait=` not met, or the
    /// machine too busy), by job name: since when, and whether the
    /// long-wait notice already went out. Cleared when the job fires.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub waiting: HashMap<String, WaitRecord>,
    /// Numbers of one-off jobs whose turn was skipped (a one-time pause was
    /// spent on them) rather than run. They are stamped fired like a run one
    /// so the loop never picks them again, but their work was never done:
    /// `wait=job:#` must not treat them as finished.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub skipped: std::collections::BTreeSet<u32>,
}

/// See [`CronState::waiting`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitRecord {
    /// First time this job was held back.
    pub since: DateTime<Utc>,
    /// The「還在等」notice was posted; never posted twice.
    #[serde(default)]
    pub noticed: bool,
    /// What it was still waiting for at the latest check, in words for
    /// people (shown in /joblist).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// Errors raised while loading or persisting cron data.
#[derive(Debug, Error)]
pub enum CronError {
    /// I/O failure on schedule.yaml or state.json.
    #[error("io on {path}: {source}")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// schedule.yaml YAML parse failure.
    #[error("parsing {path}: {source}")]
    Parse {
        /// Path that failed.
        path: PathBuf,
        /// Underlying serde_yaml error.
        #[source]
        source: serde_yaml::Error,
    },
    /// schedule.yaml has a job with neither interval nor daily_at set
    /// (or some equally invalid combination).
    #[error("job {name:?} has invalid schedule: {reason}")]
    InvalidJob {
        /// Job name from the YAML.
        name: String,
        /// Specifically what's wrong.
        reason: String,
    },
    /// Two jobs declare the same explicit `id` — ambiguous, refuse to load
    /// rather than silently pick one (a pause keyed on that id would hit the
    /// wrong job).
    #[error("duplicate cron job id {id}: jobs {first:?} and {second:?} both claim it")]
    DuplicateId {
        /// The colliding id.
        id: u32,
        /// First job name seen with this id.
        first: String,
        /// Second job name seen with this id.
        second: String,
    },
    /// state.json was malformed — bail rather than silently lose history.
    #[error("parsing state {path}: {source}")]
    State {
        /// Path that failed.
        path: PathBuf,
        /// Underlying serde_json error.
        #[source]
        source: serde_json::Error,
    },
}

pub const DONE_RETENTION: chrono::Duration = chrono::Duration::days(7);

/// What [`CronStore::archive_fired_once`] moved.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ArchiveOutcome {
    /// Jobs removed from the live list.
    pub archived: usize,
    pub files: Vec<PathBuf>,
}

/// Loaded jobs + run-history state. Single struct so the scheduler has
/// one place to mutate when a fire completes.
#[derive(Debug, Clone)]
pub struct CronStore {
    /// `<data_dir>/cron/`.
    pub root: PathBuf,
    /// All declared jobs (enabled and disabled).
    pub jobs: Vec<CronJob>,
    /// Scheduling state, including the last scheduled firing of each job.
    pub state: CronState,
    pub schedule_fingerprint: u64,
}

/// Content hash for external-edit detection. Not cryptographic — only ever
/// compared against a hash computed by this same process.
fn content_fingerprint(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

#[derive(Debug, Deserialize)]
struct ScheduleFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    jobs: Vec<CronJob>,
}

fn default_version() -> u32 {
    1
}

impl CronStore {
    /// Load schedule.yaml + state.json. Missing files = empty store, so
    /// kage boots cleanly on a fresh data dir. Validation: every job
    /// must have a parseable schedule and a non-empty agent + prompt.
    pub fn load(data_dir: &Path) -> Result<Self, CronError> {
        Self::load_at(data_dir, Utc::now())
    }

    /// [`Self::load`] with an injectable clock. The clock only decides which
    /// fired one-offs are stale enough to leave for `cron/archive/` during the
    /// startup sweep ([`Self::archive_fired_once`]); everything else is
    /// clock-free.
    pub fn load_at(data_dir: &Path, now: DateTime<Utc>) -> Result<Self, CronError> {
        let root = data_dir.join("cron");
        let schedule_path = root.join("schedule.yaml");
        let state_path = root.join("state.json");

        let (jobs, schedule_fingerprint) = if schedule_path.exists() {
            let raw = std::fs::read_to_string(&schedule_path).map_err(|e| CronError::Io {
                path: schedule_path.clone(),
                source: e,
            })?;
            let file: ScheduleFile =
                serde_yaml::from_str(&raw).map_err(|e| CronError::Parse {
                    path: schedule_path.clone(),
                    source: e,
                })?;
            if file.version != 1 {
                return Err(CronError::InvalidJob {
                    name: "<file>".to_string(),
                    reason: format!("unsupported schedule.yaml version {}", file.version),
                });
            }
            for job in &file.jobs {
                validate_job(job)?;
            }
            (file.jobs, content_fingerprint(&raw))
        } else {
            (Vec::new(), 0)
        };

        let state = if state_path.exists() {
            let raw = std::fs::read_to_string(&state_path).map_err(|e| CronError::Io {
                path: state_path.clone(),
                source: e,
            })?;
            serde_json::from_str(&raw).map_err(|e| CronError::State {
                path: state_path.clone(),
                source: e,
            })?
        } else {
            CronState::default()
        };

        let mut store = Self {
            root,
            jobs,
            state,
            schedule_fingerprint,
        };
        // Assign ids to any job that lacks one (and reject duplicate explicit
        // ids). Persist the back-filled ids so the id assignment is stable
        // across restarts — a job's id must not shift when a later job is
        // added. No jobs (fresh data dir) = nothing to persist, so we never
        // create an empty schedule.yaml here.
        let (ids_changed, max_seen) = normalize_job_ids(&mut store.jobs, store.state.max_job_id)?;
        if max_seen > store.state.max_job_id {
            store.state.max_job_id = max_seen;
            store.save_state()?;
        }
        let swept = store.archive_fired_once(now, DONE_RETENTION)?;
        if swept.archived > 0 {
            tracing::info!(
                target: "kage::cron",
                archived = swept.archived,
                "startup sweep moved fired one-offs to cron/archive/"
            );
        }
        if ids_changed || swept.archived > 0 {
            store.save_jobs()?;
        }
        Ok(store)
    }

    /// Reload jobs from schedule.yaml without touching run history.
    /// Called after `/job` writes a new entry so the scheduler picks it
    /// up immediately without a restart. `state` (last_run) is preserved.
    pub fn reload_jobs(&mut self) -> Result<(), CronError> {
        let schedule_path = self.root.join("schedule.yaml");
        if !schedule_path.exists() {
            self.jobs = Vec::new();
            self.schedule_fingerprint = 0;
            return Ok(());
        }
        let raw = std::fs::read_to_string(&schedule_path).map_err(|e| CronError::Io {
            path: schedule_path.clone(),
            source: e,
        })?;
        let file: ScheduleFile = serde_yaml::from_str(&raw).map_err(|e| CronError::Parse {
            path: schedule_path.clone(),
            source: e,
        })?;
        for job in &file.jobs {
            validate_job(job)?;
        }
        self.jobs = file.jobs;
        self.schedule_fingerprint = content_fingerprint(&raw);
        // Same id back-fill as `load()`: a job added by editing schedule.yaml
        // directly (or via `/job`) may have no id, so assign + persist here
        // too. Otherwise the hot-reload path would leave idless jobs that the
        // /joblist skip button can't reference until the next restart.
        let (changed, max_seen) = normalize_job_ids(&mut self.jobs, self.state.max_job_id)?;
        if max_seen > self.state.max_job_id {
            self.state.max_job_id = max_seen;
            self.save_state()?;
        }
        if changed {
            self.save_jobs()?;
        }
        Ok(())
    }

    /// Remove a job by name and persist the updated list to schedule.yaml.
    /// Returns `true` if a job was found and removed.
    pub fn remove_job(&mut self, name: &str) -> Result<bool, CronError> {
        self.sync_external_edits()?;
        let before = self.jobs.len();
        self.jobs.retain(|j| j.name != name);
        let removed = self.jobs.len() < before;
        if removed {
            self.save_jobs()?;
            self.state.last_run.remove(name);
        }
        Ok(removed)
    }

    /// How many self-scheduled follow-ups `agent` still has waiting.
    ///
    /// Counts only jobs this agent booked for itself and that have not fired —
    /// the cap exists to stop an agent queueing work forever, and a job that
    /// already ran is not queued work.
    pub fn pending_self_scheduled(&self, agent: &str) -> usize {
        self.jobs
            .iter()
            .filter(|j| {
                j.created_by.as_deref() == Some(SELF_SCHEDULE_AUTHOR)
                    && j.agent == agent
                    && j.enabled
                    && j.fired_at.is_none()
            })
            .count()
    }

    /// The next job id: one above everything live AND everything ever
    /// archived (the state.json watermark). Advances the watermark.
    fn next_job_id(&mut self) -> u32 {
        let live = self.jobs.iter().filter_map(|j| j.id).max().unwrap_or(0);
        let id = live.max(self.state.max_job_id) + 1;
        self.state.max_job_id = id;
        id
    }

    pub fn add_self_scheduled(
        &mut self,
        agent: &str,
        req: &crate::bot::self_schedule::SelfScheduleRequest,
    ) -> Result<bool, CronError> {
        self.add_self_scheduled_for(agent, req, None)
    }

    /// [`Self::add_self_scheduled`], stamping who the booking is for
    /// ([`CronJob::requested_by`]).
    pub fn add_self_scheduled_for(
        &mut self,
        agent: &str,
        req: &crate::bot::self_schedule::SelfScheduleRequest,
        requested_by: Option<&Requester>,
    ) -> Result<bool, CronError> {
        let at = req.at;
        let (prompt, message, description) = if req.notify_only {
            (
                String::new(),
                Some(req.instruction.clone()),
                format!("{agent} 自己排的純文字提醒"),
            )
        } else {
            (
                req.instruction.clone(),
                None,
                format!("{agent} 自己排的後續任務"),
            )
        };
        // Pull hand-edits in FIRST — both so the cap counts the real world
        // and so the save below cannot clobber an operator edit.
        self.sync_external_edits()?;
        if self.pending_self_scheduled(agent) >= crate::bot::self_schedule::MAX_PENDING_PER_AGENT {
            return Ok(false);
        }
        // Name must be unique and human-readable in /joblist. The timestamp
        // makes it unique; the agent name makes it obvious who booked it.
        let name = format!(
            "self-{}-{}",
            agent,
            at.with_timezone(&taipei_offset()).format("%m%d-%H%M")
        );
        let mut name = name;
        let mut n = 2;
        while self.jobs.iter().any(|j| j.name == name) {
            name = format!("{name}-{n}");
            n += 1;
        }
        let id = self.next_job_id();
        self.jobs.push(CronJob {
            id: Some(id),
            name,
            schedule: Schedule::OnceAt(at.to_rfc3339()),
            agent: agent.to_string(),
            prompt,
            notify_only: req.notify_only,
            message,
            // Empty = every day. A one-off job fires on whatever day it lands
            // on; a weekday filter here could silently swallow it.
            weekdays: vec![],
            enabled: true,
            created_by: Some(SELF_SCHEDULE_AUTHOR.to_string()),
            description: Some(description),
            // Inherit the agent's configured backend rather than pinning one:
            // the agent is booking itself, not requesting a different model.
            // `model=same` says so outright, and holds against the tier.
            dispatcher: None,
            model: req.same_model.then(|| crate::bot::job_tier::SAME.to_string()),
            effort: None,
            // 輕／中／重 as the agent asked; resolved per vendor at fire time.
            tier: req.tier,
            // `limit=`, checked when the marker was read.
            limit_minutes: req.limit_minutes.map(Into::into),
            render_model: None,
            maintenance: None,
            pipeline: None,
            worklist: None,
            fired_at: None,
            render_html: false,
            // `for=#code`, resolved when the marker was read.
            linked: req.linked.clone(),
            ack: None,
            // `pick=`: the question's own buttons.
            picks: req.picks.clone(),
            requested_by: requested_by.cloned(),
            // `wait=`: checked by kage at fire time (see `ready`).
            wait: req.wait.clone(),
        });
        self.save_jobs()?;
        // The id watermark lives in state.json; persist it with the job so a
        // crash cannot hand the same number out twice.
        self.save_state()?;
        Ok(true)
    }

    pub fn cancel_self_scheduled(
        &mut self,
        agent: &str,
        id: u32,
    ) -> Result<Result<String, String>, CronError> {
        self.sync_external_edits()?;
        let Some(job) = self.jobs.iter().find(|j| j.id == Some(id)) else {
            return Ok(Err("沒有這個排程號（可能已經跑完被收走，或號碼寫錯）".into()));
        };
        if job.agent != agent {
            return Ok(Err(format!("這是 {} 的排程，不是你的", job.agent)));
        }
        if job.created_by.as_deref() != Some(SELF_SCHEDULE_AUTHOR) {
            return Ok(Err("這不是你自己排的（owner 或 /job 建的），要取消請 owner 處理".into()));
        }
        if job.fired_at.is_some() || self.state.last_run.contains_key(&job.name) {
            return Ok(Err("已經觸發過了（包括正在跑的這一棒），沒有東西可取消".into()));
        }
        if !job.enabled {
            return Ok(Err("已經停用，不會觸發".into()));
        }
        let name = job.name.clone();
        self.jobs.retain(|j| j.id != Some(id));
        self.save_jobs()?;
        Ok(Ok(name))
    }

    /// Apply one `[KAGE_SCHEDULE]`／`[KAGE_UNSCHEDULE]` request. The one entry
    /// point every reply path uses, so a path cannot book and forget to cancel.
    ///
    /// `requested_by` is whoever the turn that wrote the marker was for — the
    /// person who sent the message, or (for a scheduled turn) the job's own
    /// [`CronJob::requested_by`]. Required, not defaulted, so a new reply path
    /// has to say who it is booking for.
    pub fn apply_self_request(
        &mut self,
        agent: &str,
        req: &crate::bot::self_schedule::SelfScheduleRequest,
        requested_by: Option<&Requester>,
    ) -> Result<SelfOutcome, CronError> {
        if let Some(id) = req.cancel {
            return Ok(match self.cancel_self_scheduled(agent, id)? {
                Ok(name) => SelfOutcome::Cancelled { id, name },
                Err(why) => SelfOutcome::Refused(
                    crate::bot::self_schedule::ScheduleReject::CancelRefused { id, why },
                ),
            });
        }
        // A `wait=job:#id` that can never hold — a number kage cannot find,
        // or a recurring job, whose start already counts as a run — would
        // wait forever; say so now, while the agent can still fix the marker.
        self.sync_external_edits()?;
        for cond in &req.wait {
            if let ready::WaitCond::Job(id) = cond {
                if let Err(why) = ready::awaitable_job(self, *id) {
                    return Ok(SelfOutcome::Refused(crate::bot::self_schedule::ScheduleReject::BadWait(why)));
                }
            }
        }
        Ok(if self.add_self_scheduled_for(agent, req, requested_by)? {
            SelfOutcome::Booked
        } else {
            SelfOutcome::OverCap
        })
    }

    /// Persist the current jobs list to schedule.yaml (atomic write).
    /// Does not touch state.json / last_run.
    pub fn save_jobs(&mut self) -> Result<(), CronError> {
        std::fs::create_dir_all(&self.root).map_err(|e| CronError::Io {
            path: self.root.clone(),
            source: e,
        })?;
        let final_path = self.root.join("schedule.yaml");
        let tmp_path = self.root.join("schedule.yaml.tmp");
        #[derive(serde::Serialize)]
        struct SaveFile<'a> {
            version: u32,
            jobs: &'a Vec<CronJob>,
        }
        let body = serde_yaml::to_string(&SaveFile {
            version: 1,
            jobs: &self.jobs,
        })
        .map_err(|e| CronError::Parse {
            path: final_path.clone(),
            source: e,
        })?;
        std::fs::write(&tmp_path, &body).map_err(|e| CronError::Io {
            path: tmp_path.clone(),
            source: e,
        })?;
        std::fs::rename(&tmp_path, &final_path).map_err(|e| CronError::Io {
            path: final_path,
            source: e,
        })?;
        // What we just wrote IS the disk state now — record it so
        // [`Self::is_disk_dirty`] stays false until the next hand-edit.
        self.schedule_fingerprint = content_fingerprint(&body);
        Ok(())
    }

    /// Does schedule.yaml on disk differ from what this store last read or
    /// wrote? True means someone (the operator, an agent's file edit) changed
    /// the file behind the store's back and a reload is needed before the
    /// in-memory view — or any save — can be trusted.
    pub fn is_disk_dirty(&self) -> bool {
        let path = self.root.join("schedule.yaml");
        let disk = match std::fs::read_to_string(&path) {
            Ok(raw) => content_fingerprint(&raw),
            Err(_) => 0,
        };
        disk != self.schedule_fingerprint
    }

    pub fn sync_external_edits(&mut self) -> Result<(), CronError> {
        if self.is_disk_dirty() {
            self.reload_jobs()?;
        }
        Ok(())
    }

    /// Mark a one-time ([`Schedule::OnceAt`]) job spent after it fired: disable
    /// it and stamp `fired_at`, then persist schedule.yaml (atomic). The job is
    /// kept as a record, not removed, so `/joblist` can show it as ⏸ 已完成.
    /// A missing `name` still persists (harmless no-op mutation) so the caller
    /// has a single return path. Persistence uses the same atomic write as
    /// [`Self::save_jobs`].
    pub fn retire_once(&mut self, name: &str, fired_at: String) -> Result<(), CronError> {
        self.sync_external_edits()?;
        if let Some(j) = self.jobs.iter_mut().find(|j| j.name == name) {
            j.enabled = false;
            j.fired_at = Some(fired_at);
        }
        // Every retirement is also the sweep: the list only grows here, so
        // this is where records older than DONE_RETENTION leave for
        // cron/archive/ and the live file never again fills with history.
        let swept = self.archive_fired_once(Utc::now(), DONE_RETENTION)?;
        if swept.archived > 0 {
            tracing::info!(
                target: "kage::cron",
                archived = swept.archived,
                "fired one-offs moved to cron/archive/"
            );
        }
        self.save_jobs()
    }

    /// Move the live one-off job `name` to fire at `until` instead — its
    /// `wait=` conditions are not met yet (see [`ready`]). `last_run` is left
    /// alone: nothing fired, so the job stays cancellable and is not "spent".
    ///
    /// Hand-edits are pulled in first like every other mutation here. A
    /// failed re-read (a half-typed hand edit) does not stop the move, so a
    /// broken file cannot turn the scheduler loop into a tight re-pick of the
    /// same due job — but then only the in-memory copy moves: writing the
    /// whole stale list back would wipe the edit. `Ok(false)` = no live,
    /// unfired one-off job by that name (removed or edited by hand meanwhile).
    pub fn defer_once(&mut self, name: &str, seen_at: &str, until: DateTime<Utc>) -> Result<bool, CronError> {
        let disk_readable = match self.sync_external_edits() {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(
                    target: "kage::cron",
                    job = name,
                    "schedule.yaml re-read before moving a waiting job failed — moving the in-memory copy only, the file is left as it is: {e}"
                );
                false
            }
        };
        // The decision was made on `seen_at`; a time changed by hand since
        // then is the operator's and stays (the loop looks at it afresh).
        let same_time = |at: &str| match (parse_once_at(at), parse_once_at(seen_at)) {
            (Ok(a), Ok(b)) => a == b,
            _ => at == seen_at,
        };
        let Some(job) = self
            .jobs
            .iter_mut()
            .find(|j| j.name == name && j.fired_at.is_none() && matches!(&j.schedule, Schedule::OnceAt(at) if same_time(at)))
        else {
            return Ok(false);
        };
        let at = until
            .with_timezone(&taipei_offset())
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        job.schedule = Schedule::OnceAt(at);
        if disk_readable {
            self.save_jobs()?;
        }
        Ok(true)
    }

    /// Note that job `name` was held back at `now`. Returns `Some(since)` the
    /// one time the hold has lasted [`ready::WAIT_NOTICE_AFTER`] and no
    /// notice went out yet (it is then marked sent); `None` otherwise.
    /// Records of jobs no longer in the list are dropped on the way.
    pub fn note_waiting(
        &mut self,
        name: &str,
        now: DateTime<Utc>,
        reason: &str,
    ) -> Result<Option<DateTime<Utc>>, CronError> {
        let live: HashSet<&str> = self.jobs.iter().map(|j| j.name.as_str()).collect();
        self.state.waiting.retain(|n, _| live.contains(n.as_str()) || n == name);
        let rec = self
            .state
            .waiting
            .entry(name.to_string())
            .or_insert(WaitRecord { since: now, noticed: false, reason: String::new() });
        rec.reason = reason.to_string();
        let notify = (!rec.noticed && now - rec.since >= ready::WAIT_NOTICE_AFTER).then_some(rec.since);
        self.save_state()?;
        Ok(notify)
    }

    /// The long-wait notice for `name` went out: never send it again. Called
    /// only after the post, so a failed or interrupted send is tried again at
    /// the next check instead of being lost.
    pub fn mark_noticed(&mut self, name: &str) -> Result<(), CronError> {
        if let Some(rec) = self.state.waiting.get_mut(name) {
            if !rec.noticed {
                rec.noticed = true;
                self.save_state()?;
            }
        }
        Ok(())
    }

    /// The one-off `id` was skipped, not run (see [`CronState::skipped`]).
    pub fn mark_skipped(&mut self, id: u32) -> Result<(), CronError> {
        if self.state.skipped.insert(id) {
            self.save_state()?;
        }
        Ok(())
    }

    /// The job is going ahead: forget that it waited.
    pub fn clear_waiting(&mut self, name: &str) -> Result<(), CronError> {
        if self.state.waiting.remove(name).is_some() {
            self.save_state()?;
        }
        Ok(())
    }

    /// Flip `enabled` on the live job with this id (the ▶ 啟用 button on the
    /// ⏸ list; symmetric for a pause). Returns the job's name, `None` when no
    /// live job has that id. Hand-edits are pulled in first and the result is
    /// persisted — the same contract as every other mutation here.
    pub fn set_enabled(&mut self, id: u32, enabled: bool) -> Result<Option<String>, CronError> {
        self.sync_external_edits()?;
        let Some(job) = self.jobs.iter_mut().find(|j| j.id == Some(id)) else {
            return Ok(None);
        };
        job.enabled = enabled;
        let name = job.name.clone();
        self.save_jobs()?;
        Ok(Some(name))
    }

    /// Change the live job with this id and persist (hand-edits pulled in
    /// first). `None` when no live job has that id; otherwise what `f`
    /// returned. Used by the ✅／⏰ reminder buttons (see [`ack`]).
    pub fn modify_by_id<R>(&mut self, id: u32, f: impl FnOnce(&mut CronJob) -> R) -> Result<Option<R>, CronError> {
        self.sync_external_edits()?;
        let Some(job) = self.jobs.iter_mut().find(|j| j.id == Some(id)) else {
            return Ok(None);
        };
        let out = f(job);
        self.save_jobs()?;
        Ok(Some(out))
    }

    /// Change one job by name and persist (hand-edits pulled in first, so the
    /// save cannot clobber them). `false` when no job has that name.
    pub fn modify_job(&mut self, name: &str, f: impl FnOnce(&mut CronJob)) -> Result<bool, CronError> {
        self.sync_external_edits()?;
        let Some(job) = self.jobs.iter_mut().find(|j| j.name == name) else {
            return Ok(false);
        };
        f(job);
        self.save_jobs()?;
        Ok(true)
    }

    pub fn archive_fired_once(
        &mut self,
        now: DateTime<Utc>,
        retention: chrono::Duration,
    ) -> Result<ArchiveOutcome, CronError> {
        let cutoff = now - retention;
        let mut by_month: std::collections::BTreeMap<String, Vec<CronJob>> = Default::default();
        for job in &self.jobs {
            let instant: DateTime<Utc> = match job.fired_at.as_deref() {
                Some(stamp) => match DateTime::parse_from_rfc3339(stamp) {
                    Ok(t) => t.with_timezone(&Utc),
                    Err(_) => continue,
                },
                None => match (&job.schedule, job.enabled) {
                    (Schedule::OnceAt(s), false) => match parse_once_at(s) {
                        Ok(t) => t,
                        Err(_) => continue,
                    },
                    _ => continue,
                },
            };
            if instant > cutoff {
                continue;
            }
            let month = instant.with_timezone(&taipei_offset()).format("%Y-%m").to_string();
            by_month.entry(month).or_default().push(job.clone());
        }
        let mut outcome = ArchiveOutcome::default();
        if by_month.is_empty() {
            return Ok(outcome);
        }
        let dir = self.root.join("archive");
        std::fs::create_dir_all(&dir).map_err(|e| CronError::Io {
            path: dir.clone(),
            source: e,
        })?;
        let mut moved: std::collections::HashSet<String> = Default::default();
        for (month, jobs) in by_month {
            let path = dir.join(format!("done-{month}.yaml"));
            let mut existing: Vec<CronJob> = if path.exists() {
                let raw = std::fs::read_to_string(&path).map_err(|e| CronError::Io {
                    path: path.clone(),
                    source: e,
                })?;
                let file: ScheduleFile = serde_yaml::from_str(&raw).map_err(|e| CronError::Parse {
                    path: path.clone(),
                    source: e,
                })?;
                file.jobs
            } else {
                Vec::new()
            };
            for job in jobs {
                moved.insert(job.name.clone());
                if existing.iter().any(|j| j.name == job.name) {
                    continue;
                }
                existing.push(job);
            }
            #[derive(serde::Serialize)]
            struct ArchiveFile<'a> {
                version: u32,
                jobs: &'a Vec<CronJob>,
            }
            let body = serde_yaml::to_string(&ArchiveFile {
                version: 1,
                jobs: &existing,
            })
            .map_err(|e| CronError::Parse {
                path: path.clone(),
                source: e,
            })?;
            let tmp = dir.join(format!("done-{month}.yaml.tmp"));
            std::fs::write(&tmp, &body).map_err(|e| CronError::Io {
                path: tmp.clone(),
                source: e,
            })?;
            std::fs::rename(&tmp, &path).map_err(|e| CronError::Io {
                path: path.clone(),
                source: e,
            })?;
            outcome.files.push(path);
        }
        outcome.archived = moved.len();
        // Ids leave the live list here, but the watermark does not need to
        // absorb them: every path that puts an id INTO the live list already
        // raised `state.max_job_id` and persisted it (load / reload /
        // next_job_id), so the archived numbers are below it by construction.
        // Verified by mutation: dropping an absorb here cannot change a test.
        self.jobs.retain(|j| !moved.contains(&j.name));
        for name in &moved {
            self.state.last_run.remove(name);
        }
        self.save_state()?;
        Ok(outcome)
    }

    /// Persist run history. Atomic via write-to-temp-then-rename to
    /// avoid leaving a partial state.json behind on crash.
    pub fn save_state(&self) -> Result<(), CronError> {
        std::fs::create_dir_all(&self.root).map_err(|e| CronError::Io {
            path: self.root.clone(),
            source: e,
        })?;
        let final_path = self.root.join("state.json");
        let tmp_path = self.root.join("state.json.tmp");
        let body = serde_json::to_string_pretty(&self.state).map_err(|e| CronError::State {
            path: final_path.clone(),
            source: e,
        })?;
        std::fs::write(&tmp_path, body).map_err(|e| CronError::Io {
            path: tmp_path.clone(),
            source: e,
        })?;
        std::fs::rename(&tmp_path, &final_path).map_err(|e| CronError::Io {
            path: final_path,
            source: e,
        })?;
        Ok(())
    }

    /// Compute when `job` next fires, given `now`. Returns `None` if
    /// the job is disabled.
    pub fn next_due(&self, job: &CronJob, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        if !job.enabled {
            return None;
        }
        let last = self.state.last_run.get(&job.name).copied();

        // OnceAt jobs are self-contained: they fire exactly once and then
        // retire (enabled → false + fired_at set). `fired_at` present is a
        // belt-and-braces guard beyond the `enabled` check above, so a spent
        // job never re-schedules even if it somehow stayed enabled. Never run
        // → return the target instant directly; if it's already in the past the
        // scheduler catch-up fires it immediately (same as a missed daily slot).
        if let Schedule::OnceAt(s) = &job.schedule {
            if job.fired_at.is_some() {
                return None;
            }
            return Some(parse_once_at(s).expect("validated at load"));
        }

        // For MonthlyOn jobs: mirror the DailyAt missed-slot check below — if
        // this month's slot has passed but we haven't fired this month yet,
        // return it directly so the scheduler loop (`due <= now`) fires the
        // catch-up instead of waiting for next month.
        if let Schedule::MonthlyOn { day, at } = &job.schedule {
            let tz = taipei_offset();
            let now_local = now.with_timezone(&tz);
            let t = NaiveTime::parse_from_str(at, "%H:%M").expect("validated at load");
            let this_fire = monthly_fire(now_local.year(), now_local.month(), *day, t, &tz);
            if this_fire <= now {
                // weekdays are mutually exclusive with monthly (validated at
                // load), so no weekday filtering applies here.
                let already_ran_this_month = last
                    .map(|l| {
                        let ll = l.with_timezone(&tz);
                        ll.year() == now_local.year() && ll.month() == now_local.month()
                    })
                    .unwrap_or(false);
                if !already_ran_this_month {
                    return Some(this_fire);
                }
            }
        }

        // For DailyAt jobs: check whether today's scheduled slot has passed
        // but hasn't been run yet. `next_fire` always returns a *strictly*
        // future time, so without this check the scheduler loop condition
        // (`due <= now`) is never satisfied and the job never fires.
        if let Schedule::DailyAt(hhmm) = &job.schedule {
            let tz = taipei_offset();
            let now_local = now.with_timezone(&tz);
            let today = now_local.date_naive();
            let t = NaiveTime::parse_from_str(hhmm, "%H:%M").expect("validated at load");
            if let Some(today_fire_local) =
                tz.from_local_datetime(&today.and_time(t)).single()
            {
                let today_fire_utc = today_fire_local.with_timezone(&Utc);
                if today_fire_utc <= now {
                    let is_weekday_ok = job.weekdays.is_empty()
                        || job
                            .weekdays
                            .contains(&today_fire_local.weekday().number_from_monday());
                    if is_weekday_ok {
                        let already_ran_today = last
                            .map(|l| l.with_timezone(&tz).date_naive() == today)
                            .unwrap_or(false);
                        if !already_ran_today {
                            return Some(today_fire_utc);
                        }
                    }
                }
            }
        }

        Some(next_fire_on_weekdays(&job.schedule, last, now, &job.weekdays))
    }
}

/// Ensure every job has a unique numeric [`CronJob::id`]. Jobs with an
/// explicit id keep it; jobs without one are assigned `max(existing) + 1`
/// in list order (counting from 1 when no ids exist yet). Two jobs sharing
/// an explicit id is a [`CronError::DuplicateId`] — we refuse rather than
/// pick a winner, because a pause keyed on that id would target the wrong
/// job. Returns `true` when at least one id was newly assigned, so the
/// caller knows to persist. Pure aside from mutating the slice.
/// Back-fill missing ids above `floor` (the state.json watermark) and above
/// every explicit id. Returns `(changed, highest id now in use)`.
fn normalize_job_ids(jobs: &mut [CronJob], floor: u32) -> Result<(bool, u32), CronError> {
    // Pass 1: collect explicit ids, detect collisions, track the max.
    let mut seen: HashMap<u32, String> = HashMap::new();
    let mut max_id: u32 = floor;
    for job in jobs.iter() {
        if let Some(id) = job.id {
            if let Some(first) = seen.get(&id) {
                return Err(CronError::DuplicateId {
                    id,
                    first: first.clone(),
                    second: job.name.clone(),
                });
            }
            seen.insert(id, job.name.clone());
            max_id = max_id.max(id);
        }
    }
    // Pass 2: back-fill the gaps.
    let mut changed = false;
    for job in jobs.iter_mut() {
        if job.id.is_none() {
            max_id += 1;
            job.id = Some(max_id);
            changed = true;
        }
    }
    Ok((changed, max_id))
}

fn validate_job(job: &CronJob) -> Result<(), CronError> {
    if job.name.trim().is_empty() {
        return Err(CronError::InvalidJob {
            name: "<empty>".to_string(),
            reason: "name cannot be empty".into(),
        });
    }
    // Work-list jobs: one kind only, an agent to run as, a file, a deadline
    // that parses. Their prompts come from the list items, so the job-level
    // `prompt` is not required.
    if let Some(wl) = &job.worklist {
        let invalid = |reason: &str| CronError::InvalidJob {
            name: job.name.clone(),
            reason: reason.to_string(),
        };
        if job.pipeline.is_some() || job.maintenance.is_some() || job.notify_only {
            return Err(invalid(
                "worklist jobs cannot also be pipeline / maintenance / notify_only",
            ));
        }
        if job.render_html {
            return Err(invalid("render_html cannot be combined with worklist"));
        }
        if job.agent.trim().is_empty() {
            return Err(invalid("worklist job needs an agent (its identity/repo/grounding)"));
        }
        if wl.file.trim().is_empty() {
            return Err(invalid("worklist needs a file"));
        }
        if let Err(e) = wl.deadline_time() {
            return Err(invalid(&e));
        }
        return Ok(());
    }
    // Pipeline jobs are mutually exclusive with maintenance / notify_only, run
    // under the job's `agent` (required), and carry their prompts per-stage
    // (so the job-level `prompt` is NOT required). Fail loud on a mixed spec.
    if let Some(pipeline) = &job.pipeline {
        if job.maintenance.is_some() {
            return Err(CronError::InvalidJob {
                name: job.name.clone(),
                reason: "job cannot set both `pipeline` and `maintenance`".into(),
            });
        }
        if job.notify_only {
            return Err(CronError::InvalidJob {
                name: job.name.clone(),
                reason: "pipeline jobs cannot be notify_only".into(),
            });
        }
        if job.agent.trim().is_empty() {
            return Err(CronError::InvalidJob {
                name: job.name.clone(),
                reason: "pipeline job needs an agent (its identity/repo/grounding)".into(),
            });
        }
        if pipeline.stages.is_empty() {
            return Err(CronError::InvalidJob {
                name: job.name.clone(),
                reason: "pipeline must have at least one stage".into(),
            });
        }
        for (i, stage) in pipeline.stages.iter().enumerate() {
            if stage.prompt.trim().is_empty() {
                return Err(CronError::InvalidJob {
                    name: job.name.clone(),
                    reason: format!("pipeline stage {} has an empty prompt", i + 1),
                });
            }
        }
    } else if job.maintenance.is_none() {
        // Maintenance jobs deliberately carry no `agent` / `prompt` (they
        // operate across a list of agents defined inside the `maintenance`
        // block), so the per-agent dispatch validation below is skipped for
        // them (and for pipeline jobs, handled above).
        if job.agent.trim().is_empty() {
            return Err(CronError::InvalidJob {
                name: job.name.clone(),
                reason: "agent cannot be empty".into(),
            });
        }
        if !job.notify_only && job.prompt.trim().is_empty() {
            return Err(CronError::InvalidJob {
                name: job.name.clone(),
                reason: "prompt cannot be empty (set notify_only: true to use message instead)"
                    .into(),
            });
        }
    }
    // render_html only applies to jobs that produce a text report (dispatch /
    // pipeline). notify_only posts a fixed string (nothing to typeset) and
    // maintenance produces no agent-facing report, so combining either with
    // render_html is a config error rather than a silent no-op.
    if job.render_html {
        if job.notify_only {
            return Err(CronError::InvalidJob {
                name: job.name.clone(),
                reason: "render_html cannot be combined with notify_only".into(),
            });
        }
        if job.maintenance.is_some() {
            return Err(CronError::InvalidJob {
                name: job.name.clone(),
                reason: "render_html cannot be combined with maintenance".into(),
            });
        }
    }
    if job.weekdays.iter().any(|d| !(1..=7).contains(d)) {
        return Err(CronError::InvalidJob {
            name: job.name.clone(),
            reason: "weekdays must use ISO values 1..7".into(),
        });
    }
    match &job.schedule {
        Schedule::IntervalSeconds(n) => {
            if *n == 0 {
                return Err(CronError::InvalidJob {
                    name: job.name.clone(),
                    reason: "interval_seconds must be > 0".into(),
                });
            }
        }
        Schedule::DailyAt(hhmm) => {
            NaiveTime::parse_from_str(hhmm, "%H:%M").map_err(|e| CronError::InvalidJob {
                name: job.name.clone(),
                reason: format!("daily_at must be HH:MM in 24h form: {e}"),
            })?;
        }
        Schedule::MonthlyOn { day, at } => {
            if !(1..=31).contains(day) {
                return Err(CronError::InvalidJob {
                    name: job.name.clone(),
                    reason: format!("monthly_on day must be 1..=31, got {day}"),
                });
            }
            NaiveTime::parse_from_str(at, "%H:%M").map_err(|e| CronError::InvalidJob {
                name: job.name.clone(),
                reason: format!("monthly_on `at` must be HH:MM in 24h form: {e}"),
            })?;
            if !job.weekdays.is_empty() {
                return Err(CronError::InvalidJob {
                    name: job.name.clone(),
                    reason: "monthly_on is mutually exclusive with weekdays".into(),
                });
            }
        }
        Schedule::OnceAt(s) => {
            parse_once_at(s).map_err(|reason| CronError::InvalidJob {
                name: job.name.clone(),
                reason,
            })?;
            if !job.weekdays.is_empty() {
                return Err(CronError::InvalidJob {
                    name: job.name.clone(),
                    reason: "once_at is mutually exclusive with weekdays".into(),
                });
            }
        }
    }
    Ok(())
}

/// Compute the next fire time and skip candidates whose local Taiwan weekday
/// is not in `weekdays`. `weekdays` uses ISO values: Monday = 1, Sunday = 7.
pub fn next_fire_on_weekdays(
    schedule: &Schedule,
    last_run: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    weekdays: &[u32],
) -> DateTime<Utc> {
    let mut candidate = next_fire(schedule, last_run, now);
    if weekdays.is_empty() {
        return candidate;
    }

    let tz = taipei_offset();
    while !weekdays.contains(&candidate.with_timezone(&tz).weekday().number_from_monday()) {
        let local = candidate.with_timezone(&tz);
        let next_day = local
            .date_naive()
            .succ_opt()
            .expect("date arithmetic doesn't overflow within bot lifetime");
        candidate = tz
            .from_local_datetime(&next_day.and_time(local.time()))
            .single()
            .expect("Asia/Taipei has no DST jumps")
            .with_timezone(&Utc);
    }
    candidate
}

/// Compute the next fire time after `now`, given the last successful run.
///
/// Pure function — extracted so unit tests can drive it without an
/// on-disk store.
pub fn next_fire(
    schedule: &Schedule,
    last_run: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> DateTime<Utc> {
    match schedule {
        Schedule::IntervalSeconds(secs) => {
            let dt = chrono::Duration::seconds(*secs as i64);
            match last_run {
                Some(last) => {
                    let candidate = last + dt;
                    // If we're already past the next slot (e.g. process was
                    // off for hours), fire immediately rather than queueing
                    // up a backlog — operator can adjust schedule.yaml if
                    // they want strict "every N seconds without catch-up".
                    candidate.max(now)
                }
                None => now + dt,
            }
        }
        Schedule::DailyAt(hhmm) => {
            let t = NaiveTime::parse_from_str(hhmm, "%H:%M")
                .expect("validated at load time");
            let tz = taipei_offset();
            let today_local = now.with_timezone(&tz).date_naive();
            let mut candidate_local = tz
                .from_local_datetime(&today_local.and_time(t))
                .single()
                .expect("HH:MM in Asia/Taipei has no DST jumps");
            // If today's slot already passed (or is exactly now), use
            // tomorrow's. Use strictly-greater so a fire at exactly the
            // boundary doesn't double-trigger.
            if candidate_local <= now.with_timezone(&tz) {
                let tomorrow = today_local
                    .succ_opt()
                    .expect("date arithmetic doesn't overflow within bot lifetime");
                candidate_local = tz
                    .from_local_datetime(&tomorrow.and_time(t))
                    .single()
                    .expect("HH:MM in Asia/Taipei has no DST jumps");
            }
            // If we already ran today *after* the slot, push to tomorrow.
            if let Some(last) = last_run {
                let last_local = last.with_timezone(&tz);
                if last_local.date_naive() == candidate_local.date_naive() {
                    let tomorrow = candidate_local
                        .date_naive()
                        .succ_opt()
                        .expect("date arithmetic");
                    candidate_local = tz
                        .from_local_datetime(&tomorrow.and_time(t))
                        .single()
                        .expect("HH:MM");
                }
            }
            // Defensive: when the bot has been off for many days the
            // computed candidate could now be in the past again — push
            // forward day-by-day until it's strictly after `now`.
            while candidate_local <= now.with_timezone(&tz) {
                let next_day = candidate_local
                    .date_naive()
                    .succ_opt()
                    .expect("date arithmetic");
                candidate_local = tz
                    .from_local_datetime(&next_day.and_time(t))
                    .single()
                    .expect("HH:MM");
            }
            // Hint: Datelike imported above for future date math callers.
            let _ = candidate_local.year();
            candidate_local.with_timezone(&Utc)
        }
        Schedule::MonthlyOn { day, at } => {
            let t = NaiveTime::parse_from_str(at, "%H:%M").expect("validated at load time");
            let tz = taipei_offset();
            let now_local = now.with_timezone(&tz);
            // Start with this month's occurrence (short-month clamped).
            let mut candidate = monthly_fire(now_local.year(), now_local.month(), *day, t, &tz);
            // This month's slot already passed (or is exactly now) → next month.
            if candidate <= now {
                let c = candidate.with_timezone(&tz);
                let (y, m) = next_month(c.year(), c.month());
                candidate = monthly_fire(y, m, *day, t, &tz);
            }
            // Already fired this month → push to next month.
            if let Some(last) = last_run {
                let last_local = last.with_timezone(&tz);
                let c = candidate.with_timezone(&tz);
                if last_local.year() == c.year() && last_local.month() == c.month() {
                    let (y, m) = next_month(c.year(), c.month());
                    candidate = monthly_fire(y, m, *day, t, &tz);
                }
            }
            // Defensive: bot off for months → walk forward until strictly future.
            while candidate <= now {
                let c = candidate.with_timezone(&tz);
                let (y, m) = next_month(c.year(), c.month());
                candidate = monthly_fire(y, m, *day, t, &tz);
            }
            candidate
        }
        Schedule::OnceAt(s) => {
            // A one-time job's "next fire" is simply its target instant. Whether
            // it is still due (never fired) or spent (fired_at/disabled → None)
            // is decided in `next_due`; this pure fn just yields the instant.
            parse_once_at(s).expect("validated at load time")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn iso(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn wake(at: DateTime<Utc>, text: &str) -> crate::bot::self_schedule::SelfScheduleRequest {
        crate::bot::self_schedule::SelfScheduleRequest {
            at,
            instruction: text.to_string(),
            notify_only: false,
            link_code: None,
            linked: None,
            cancel: None,
            picks: Vec::new(),
            tier: None,
            same_model: false,
            limit_minutes: None,
            wait: Vec::new(),
        }
    }

    #[test]
    fn a_long_wait_is_announced_once_and_forgotten_when_the_job_goes_ahead() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let t0 = Utc::now() + chrono::Duration::days(1);
        assert!(store.add_self_scheduled("總管", &wake(t0, "第二段")).unwrap());
        let name = store.jobs[0].name.clone();
        assert_eq!(store.note_waiting(&name, t0, "#9 跑完").unwrap(), None, "剛開始等");
        assert_eq!(store.state.waiting[&name].reason, "#9 跑完", "記下在等什麼");
        let almost = t0 + ready::WAIT_NOTICE_AFTER - chrono::Duration::minutes(5);
        assert_eq!(store.note_waiting(&name, almost, "CPU 壓力 70.0%").unwrap(), None, "還不到 12 小時");
        assert_eq!(store.state.waiting[&name].reason, "CPU 壓力 70.0%", "換成最新一次在等的");
        assert_eq!(store.state.waiting[&name].since, t0, "開始等的時間不變");
        let past = t0 + ready::WAIT_NOTICE_AFTER;
        assert_eq!(store.note_waiting(&name, past, "#9 跑完").unwrap(), Some(t0), "滿 12 小時通知一次，從第一次被擋算起");
        assert_eq!(
            store.note_waiting(&name, past + chrono::Duration::minutes(5), "#9 跑完").unwrap(),
            Some(t0),
            "還沒送出去（沒標已通知）就還要通知——送失敗或中途重啟不能就此再也不通知"
        );
        assert!(!CronStore::load(dir.path()).unwrap().state.waiting[&name].noticed, "沒標就不能寫成已通知");
        store.mark_noticed(&name).unwrap();
        assert_eq!(store.note_waiting(&name, past + chrono::Duration::hours(1), "#9 跑完").unwrap(), None, "送出去之後不重發");
        let disk = CronStore::load(dir.path()).unwrap();
        assert_eq!(
            disk.state.waiting.get(&name),
            Some(&WaitRecord { since: t0, noticed: true, reason: "#9 跑完".into() }),
            "重啟後也記得已通知、在等什麼"
        );
        store.clear_waiting(&name).unwrap();
        assert!(CronStore::load(dir.path()).unwrap().state.waiting.is_empty(), "開始了就清掉");
        store.state.waiting.insert("gone".into(), WaitRecord { since: t0, noticed: false, reason: String::new() });
        store.note_waiting(&name, past, "x").unwrap();
        assert!(!store.state.waiting.contains_key("gone"), "已經不在排程裡的紀錄順手清掉");
    }

    /// Two jobs held at the same time: checking one must not drop the other's
    /// record — a dropped record restarts its clock, so it would never reach
    /// the long-wait notice however long it waits.
    #[test]
    fn checking_one_held_job_keeps_the_other_jobs_record() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let t0 = Utc::now() + chrono::Duration::days(1);
        assert!(store.add_self_scheduled("總管", &wake(t0, "第一段")).unwrap());
        assert!(store.add_self_scheduled("總管", &wake(t0 + chrono::Duration::minutes(10), "第二段")).unwrap());
        let (a, b) = (store.jobs[0].name.clone(), store.jobs[1].name.clone());
        assert_ne!(a, b);
        store.note_waiting(&a, t0, "x").unwrap();
        store.note_waiting(&b, t0, "y").unwrap();
        assert_eq!(store.state.waiting.get(&a).map(|r| r.since), Some(t0), "checking b keeps a's record");
        let past = t0 + ready::WAIT_NOTICE_AFTER;
        assert_eq!(store.note_waiting(&a, past, "x").unwrap(), Some(t0), "a is announced, counted from its first hold");
        assert_eq!(store.note_waiting(&b, past, "y").unwrap(), Some(t0), "and so is b");
    }

    #[test]
    fn booking_a_wait_on_a_job_number_that_does_not_exist_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let at = Utc::now() + chrono::Duration::hours(1);
        let mut req = wake(at, "第二段");
        req.wait = vec![ready::WaitCond::Job(4242)];
        match store.apply_self_request("總管", &req, None).unwrap() {
            SelfOutcome::Refused(r) => {
                let why = r.explain();
                assert!(why.contains("job:#4242") && why.contains("找不到"), "{why}");
            }
            other => panic!("要退回，收到 {other:?}"),
        }
        assert!(store.jobs.is_empty(), "退回就沒有排進去");
        assert!(matches!(store.apply_self_request("總管", &wake(at, "第一段"), None).unwrap(), SelfOutcome::Booked));
        let first = store.jobs[0].id.unwrap();
        req.wait = vec![ready::WaitCond::Job(first)];
        assert!(matches!(store.apply_self_request("總管", &req, None).unwrap(), SelfOutcome::Booked), "等排程裡有的號碼");
    }

    #[test]
    fn booking_a_wait_on_a_recurring_job_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cron = dir.path().join("cron");
        std::fs::create_dir_all(&cron).unwrap();
        std::fs::write(
            cron.join("schedule.yaml"),
            "version: 1\njobs:\n- id: 5\n  name: morning\n  schedule: !daily_at \"08:00\"\n  agent: 總管\n  prompt: p\n",
        )
        .unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let mut req = wake(Utc::now() + chrono::Duration::hours(1), "早報跑完再整理");
        req.wait = vec![ready::WaitCond::Job(5)];
        match store.apply_self_request("總管", &req, None).unwrap() {
            SelfOutcome::Refused(r) => {
                let why = r.explain();
                assert!(why.contains("job:#5") && why.contains("週期性"), "{why}");
            }
            other => panic!("週期性的開始就算跑過，等它要退回，收到 {other:?}"),
        }
        assert_eq!(store.jobs.len(), 1, "退回就沒有排進去");
    }

    fn reader_agent(allowed: &[&str]) -> crate::agents::LoadedAgent {
        crate::agents::LoadedAgent {
            handle: crate::agents::AgentHandle {
                name: "旅遊".into(),
                repo_path: std::path::PathBuf::from("/tmp/旅遊"),
            },
            boundary: crate::config::BoundarySpec {
                allowed_roles: allowed.iter().map(|r| r.to_string()).collect(),
                cannot_share_with: vec![],
                allowed_skills: None,
            },
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    #[test]
    fn a_job_nobody_asked_for_acts_as_the_least_privileged_reader() {
        assert_eq!(fallback_role(&reader_agent(&["owner", "partner"])), "partner");
        assert_eq!(fallback_role(&reader_agent(&["partner", "owner"])), "partner");
        assert_eq!(fallback_role(&reader_agent(&["owner"])), "owner");
        assert_eq!(fallback_role(&reader_agent(&[])), "cron", "沒有讀者＝任何邊界都不放行");
    }

    #[test]
    fn a_job_someone_asked_for_acts_as_that_person() {
        let agent = reader_agent(&["owner", "partner"]);
        let mut job = tiered_job(crate::bot::job_tier::JobTier::Heavy);
        assert_eq!(acting_role(&job, &agent), "partner", "沒紀錄 → 退回最嚴");
        job.requested_by = Some(Requester { role: "owner".into(), name: "管理員".into() });
        assert_eq!(acting_role(&job, &agent), "owner");
    }

    /// The booking carries who it was for, survives a reload, and a request
    /// applied through the one entry point every reply path uses stamps it.
    #[test]
    fn a_booking_records_who_it_was_for() {
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let who = Requester { role: "partner".into(), name: "小藍".into() };
        let out = store
            .apply_self_request("旅遊", &wake(iso("2026-11-03T01:00:00Z"), "行前提醒"), Some(&who))
            .unwrap();
        assert!(matches!(out, SelfOutcome::Booked));
        let reloaded = CronStore::load(dir.path()).unwrap();
        let job = reloaded.jobs.iter().find(|j| j.agent == "旅遊").unwrap();
        assert_eq!(job.requested_by.as_ref(), Some(&who));
    }

    #[test]
    fn a_job_without_a_requester_round_trips_without_the_field() {
        let job = tiered_job(crate::bot::job_tier::JobTier::Heavy);
        assert!(job.requested_by.is_none());
        let yaml = serde_yaml::to_string(&job).unwrap();
        assert!(!yaml.contains("requested_by"), "舊 schedule.yaml 不該多一欄：{yaml}");
    }

    /// A booked `tier=重` job, reloaded from disk — the shape the scheduler
    /// actually fires.
    fn tiered_job(tier: crate::bot::job_tier::JobTier) -> CronJob {
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let mut req = wake(iso("2026-11-03T01:00:00Z"), "寫週報");
        req.tier = Some(tier);
        assert!(store.add_self_scheduled("總管", &req).unwrap());
        let reloaded = CronStore::load(dir.path()).unwrap();
        reloaded.jobs.iter().find(|j| j.agent == "總管").cloned().expect("job 沒有落地")
    }

    #[test]
    fn a_booked_tier_survives_reload() {
        use crate::bot::job_tier::JobTier;
        assert_eq!(tiered_job(JobTier::Heavy).tier, Some(JobTier::Heavy));
        assert_eq!(tiered_job(JobTier::Light).tier, Some(JobTier::Light));
    }

    /// `tier_override` for a config that says nothing about tiers.
    fn built_in_override(
        job: &CronJob,
        kind: Option<crate::config::DispatcherKind>,
    ) -> (Option<(crate::config::DispatcherKind, String)>, Option<crate::bot::effort::EffortLevel>) {
        tier_override(job, kind, &crate::bot::job_tier::TierSettings::default())
    }

    #[test]
    fn tier_override_follows_the_agents_vendor_at_fire_time() {
        use crate::bot::effort::EffortLevel as L;
        use crate::bot::job_tier::JobTier;
        use crate::config::DispatcherKind as K;
        let light = tiered_job(JobTier::Light);
        // Same job, two vendors → two different models: that is the point.
        assert_eq!(
            built_in_override(&light, Some(K::Claude)),
            (Some((K::Claude, "sonnet".to_string())), Some(L::L2))
        );
        assert_eq!(
            built_in_override(&light, Some(K::CodexAppServer)),
            (Some((K::CodexAppServer, "gpt-6-luna".to_string())), Some(L::L2))
        );
        // Gemini has no effort knob → the scheduler default stands.
        assert_eq!(
            built_in_override(&light, Some(K::Gemini)),
            (Some((K::Gemini, "gemini-3.5-flash".to_string())), None)
        );
        // Vendor unknown → the tier changes nothing.
        assert_eq!(built_in_override(&light, None), (None, None));
    }

    /// 中 and 重 never move a job off the model of the agent's conversation.
    #[test]
    fn normal_and_heavy_stay_on_the_agents_model() {
        use crate::bot::effort::EffortLevel as L;
        use crate::bot::job_tier::JobTier;
        use crate::config::DispatcherKind as K;
        for kind in K::ALL {
            let has_effort = *kind != K::Gemini;
            for (tier, level) in [(JobTier::Normal, L::L3), (JobTier::Heavy, L::L5)] {
                let got = built_in_override(&tiered_job(tier), Some(*kind));
                assert_eq!(got, (None, has_effort.then_some(level)), "{kind:?} {tier:?}");
            }
        }
    }

    /// The config's model runs, except for a job that says `same`: that one
    /// keeps the agent's model and still takes the tier's effort.
    #[test]
    fn the_config_moves_a_tier_and_same_holds_against_it() {
        use crate::bot::effort::EffortLevel as L;
        use crate::bot::job_tier::JobTier;
        use crate::config::DispatcherKind as K;
        let settings = serde_yaml::from_str("claude:\n  heavy: { model: opus, effort: 4 }\n").unwrap();
        let mut job = tiered_job(JobTier::Heavy);
        assert_eq!(
            tier_override(&job, Some(K::Claude), &settings),
            (Some((K::Claude, "opus".to_string())), Some(L::L4))
        );
        assert_eq!(tier_override(&job, Some(K::CodexAppServer), &settings), (None, Some(L::L5)), "another vendor");
        job.model = Some("same".into());
        assert_eq!(tier_override(&job, Some(K::Claude), &settings), (None, Some(L::L4)));
        job.dispatcher = Some(K::Codex);
        assert_eq!(tier_override(&job, Some(K::Claude), &settings), (None, Some(L::L4)));
    }

    #[test]
    fn explicit_job_fields_beat_the_tier_and_no_tier_changes_nothing() {
        use crate::bot::effort::EffortLevel as L;
        use crate::bot::job_tier::JobTier;
        use crate::config::DispatcherKind as K;
        let mut job = tiered_job(JobTier::Light);
        job.dispatcher = Some(K::Codex);
        job.model = Some("gpt-6-astra".into());
        job.effort = Some(4);
        assert_eq!(built_in_override(&job, Some(K::Claude)), (None, None));
        // An out-of-range explicit effort is not "explicit": the tier's applies.
        job.effort = Some(9);
        assert_eq!(built_in_override(&job, Some(K::Claude)), (None, Some(L::L2)));
        // A lone dispatcher (half-spec, ignored elsewhere) does not block the tier's model.
        job.model = None;
        assert_eq!(
            built_in_override(&job, Some(K::Claude)),
            (Some((K::Claude, "sonnet".to_string())), Some(L::L2))
        );
        job.tier = None;
        assert_eq!(built_in_override(&job, Some(K::Claude)), (None, None));
    }

    /// `model=same` in a booking is on the job when it comes back from disk,
    /// and a booking without it leaves no trace of the field.
    #[test]
    fn a_booking_that_asks_for_the_same_model_keeps_it_on_disk() {
        use crate::bot::job_tier::OwnModel;
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let mut req = wake(iso("2026-11-03T01:00:00Z"), "第一件");
        assert!(store.add_self_scheduled("甲", &req).unwrap());
        assert!(!std::fs::read_to_string(dir.path().join("cron/schedule.yaml")).unwrap().contains("model:"));
        req = wake(iso("2026-11-04T01:00:00Z"), "第二件");
        req.same_model = true;
        assert!(store.add_self_scheduled("甲", &req).unwrap());
        let jobs = CronStore::load(dir.path()).unwrap().jobs;
        assert_eq!(jobs.iter().map(|j| j.own_model()).collect::<Vec<_>>(), [OwnModel::Unset, OwnModel::Same]);
        assert_eq!(plan_job_dispatchers(&jobs), (vec![], vec![]), "`same` is not half a pair");
    }

    #[test]
    fn a_booked_limit_survives_reload_and_no_limit_leaves_no_trace() {
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let mut req = wake(iso("2026-11-03T01:00:00Z"), "接著做");
        assert!(store.add_self_scheduled("總管", &req).unwrap());
        let plain = std::fs::read_to_string(store.root.join("schedule.yaml")).unwrap();
        assert!(!plain.contains("limit_minutes"), "{plain}");
        req.limit_minutes = Some(180);
        assert!(store.add_self_scheduled("總管", &req).unwrap());
        let file = std::fs::read_to_string(store.root.join("schedule.yaml")).unwrap();
        assert!(file.contains("limit_minutes: 180\n"), "{file}");
        let jobs = CronStore::load(dir.path()).unwrap().jobs;
        let hour = std::time::Duration::from_secs(3600);
        assert_eq!(jobs.iter().map(own_limit).collect::<Vec<_>>(), [None, Some(hour * 3)]);
        assert_eq!(jobs.iter().map(turn_limit).collect::<Vec<_>>(), [hour, hour * 3]);
    }

    /// A number typed wrong by hand costs that one job its own limit, said in
    /// one line of the log. It must not take every other job down with it, and
    /// kage must not drop what was typed when it next writes the file.
    #[test]
    fn a_limit_kage_cannot_use_runs_with_the_default_and_the_schedule_still_loads() {
        for written in ["5", "0", "-10", "721", "99999999999", "1.5", "3h", "\"180\"", "[1, 2]"] {
            let dir = tempdir().unwrap();
            let cron = dir.path().join("cron");
            std::fs::create_dir_all(&cron).unwrap();
            let job = |name: &str, limit: &str| {
                format!("- name: {name}\n  schedule: !daily_at \"08:00\"\n  agent: a\n  prompt: p\n  limit_minutes: {limit}\n")
            };
            std::fs::write(cron.join("schedule.yaml"), format!("version: 1\njobs:\n{}{}", job("bad", written), job("good", "20"))).unwrap();
            let mut store = CronStore::load(dir.path()).unwrap_or_else(|e| panic!("{written} stops the whole schedule: {e}"));
            assert_eq!(own_limit(&store.jobs[0]), None, "{written}");
            let (logs, _guard) = crate::bot::stream::test_support::capture_logs();
            assert_eq!(turn_limit(&store.jobs[1]), std::time::Duration::from_secs(1200));
            assert_eq!(logs.take(), "", "a good limit is nothing to mention");
            assert_eq!(turn_limit(&store.jobs[0]), crate::bot::job_limit::DEFAULT, "{written}");
            let said = logs.take();
            assert_eq!(said.lines().count(), 1, "{written}: {said}");
            assert!(said.contains("limit_minutes") && said.contains("bad") && said.contains("10 to 720"), "{said}");
            store.save_jobs().unwrap();
            let again = CronStore::load(dir.path()).unwrap();
            assert_eq!(again.jobs[0].limit_minutes, store.jobs[0].limit_minutes, "what was typed is kept: {written}");
        }
    }

    #[test]
    fn a_say_request_becomes_a_notify_only_job_that_survives_reload() {
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let at = iso("2026-11-03T01:00:00Z");
        let req = crate::bot::self_schedule::SelfScheduleRequest {
            at,
            instruction: "10:30 會議，光點路會場".into(),
            notify_only: true,
            link_code: None,
            linked: None,
            cancel: None,
            picks: Vec::new(),
            tier: None,
            same_model: false,
            limit_minutes: None,
            wait: Vec::new(),
        };
        assert!(store.add_self_scheduled("健康", &req).unwrap());

        let reloaded = CronStore::load(dir.path()).unwrap();
        let j = reloaded.jobs.iter().find(|j| j.agent == "健康").expect("job 沒有落地");
        assert!(j.notify_only, "must be a notify-only job — the scheduler then posts text, no LLM");
        assert_eq!(j.message.as_deref(), Some("10:30 會議，光點路會場"));
        assert!(j.prompt.is_empty(), "nothing to dispatch");
        assert!(j.enabled);
        assert!(matches!(j.schedule, Schedule::OnceAt(_)));
        assert_eq!(j.created_by.as_deref(), Some(SELF_SCHEDULE_AUTHOR));
        // It occupies a slot like any other pending follow-up.
        assert_eq!(reloaded.pending_self_scheduled("健康"), 1);
    }

    #[test]
    fn a_self_scheduled_follow_up_persists_and_is_attributable() {
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let at = iso("2026-08-01T10:00:00Z");
        assert!(store.add_self_scheduled("財務", &wake(at, "重跑第二棒並傳報告")).unwrap());

        // 必須寫進 schedule.yaml —— 排程器讀的是那份檔案，只留在記憶體裡等於沒排。
        let reloaded = CronStore::load(dir.path()).unwrap();
        let j = reloaded.jobs.iter().find(|j| j.agent == "財務").expect("job 沒有落地");
        assert_eq!(j.prompt, "重跑第二棒並傳報告");
        assert!(j.enabled);
        assert!(matches!(j.schedule, Schedule::OnceAt(_)), "只能排一次性的");
        // 要能一眼分辨是 agent 自己排的，還是主人寫的。
        assert_eq!(j.created_by.as_deref(), Some(SELF_SCHEDULE_AUTHOR));
        // 空 weekdays = 每天都算數。一次性工作若被工作日過濾器擋掉會靜靜消失。
        assert!(j.weekdays.is_empty());
    }

    #[test]
    fn the_pending_cap_is_enforced_by_the_store_not_the_parser() {
        // parser 只看得到一則回覆；只有 store 知道前幾輪已經排了幾個。
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let at = iso("2026-08-01T10:00:00Z");
        for i in 0..crate::bot::self_schedule::MAX_PENDING_PER_AGENT {
            assert!(
                store.add_self_scheduled("財務", &wake(at + chrono::Duration::minutes(i as i64), "x")).unwrap(),
                "第 {i} 個應該要成功"
            );
        }
        assert!(
            !store.add_self_scheduled("財務", &wake(at, "超過上限")).unwrap(),
            "超過上限要拒絕，而且不寫入"
        );
        // 別的 agent 有自己的額度，不該被財務用掉。
        assert!(store.add_self_scheduled("旅遊", &wake(at, "y")).unwrap());
    }

    #[test]
    fn a_fired_follow_up_frees_a_slot() {
        // 上限限制的是「排隊中的工作」。已經跑完的不該永遠佔著名額，
        // 否則 agent 用滿三次之後就再也不能排了。
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let at = iso("2026-08-01T10:00:00Z");
        for i in 0..crate::bot::self_schedule::MAX_PENDING_PER_AGENT {
            store.add_self_scheduled("財務", &wake(at + chrono::Duration::minutes(i as i64), "x")).unwrap();
        }
        assert!(!store.add_self_scheduled("財務", &wake(at, "z")).unwrap());

        let name = store
            .jobs
            .iter()
            .find(|j| j.created_by.as_deref() == Some(SELF_SCHEDULE_AUTHOR))
            .unwrap()
            .name
            .clone();
        store.retire_once(&name, "2026-08-01T10:00:00Z".into()).unwrap();
        assert!(store.add_self_scheduled("財務", &wake(at, "z")).unwrap(), "跑完的要釋出名額");
    }


    fn self_job_id(store: &CronStore, agent: &str, prompt: &str) -> u32 {
        store
            .jobs
            .iter()
            .find(|j| j.agent == agent && j.prompt == prompt)
            .and_then(|j| j.id)
            .expect("job missing")
    }

    #[test]
    fn an_agent_cancels_its_own_pending_booking_and_it_is_gone_from_disk() {
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let at = iso("2026-10-25T04:29:00Z");
        store.add_self_scheduled("總管", &wake(at, "夜班檢查點")).unwrap();
        let id = self_job_id(&store, "總管", "夜班檢查點");
        let out = store
            .apply_self_request("總管", &crate::bot::self_schedule::SelfScheduleRequest::cancel_of(id, at), None)
            .unwrap();
        assert!(matches!(out, SelfOutcome::Cancelled { id: got, .. } if got == id), "{out:?}");
        let reloaded = CronStore::load(dir.path()).unwrap();
        assert!(reloaded.jobs.iter().all(|j| j.id != Some(id)), "cancelled job still in schedule.yaml");
        assert_eq!(reloaded.pending_self_scheduled("總管"), 0, "cancel must free the slot");
    }

    #[test]
    fn an_agent_cannot_cancel_another_agents_or_the_owners_or_a_fired_job() {
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let at = iso("2026-10-25T04:29:00Z");
        store.add_self_scheduled("財務", &wake(at, "財務的")).unwrap();
        store.add_self_scheduled("總管", &wake(at, "跑過的")).unwrap();
        store.add_self_scheduled("總管", &wake(at, "正在跑的")).unwrap();
        let theirs = self_job_id(&store, "財務", "財務的");
        let fired = self_job_id(&store, "總管", "跑過的");
        let running = self_job_id(&store, "總管", "正在跑的");
        let fired_name = store.jobs.iter().find(|j| j.id == Some(fired)).unwrap().name.clone();
        // Fired just now: retire_once sweeps with the real clock, so a fixed
        // past stamp is archived once it is DONE_RETENTION old (11/01 on).
        store.retire_once(&fired_name, Utc::now().to_rfc3339()).unwrap();
        // The job whose turn is running now: last_run is stamped before dispatch.
        let running_name = store.jobs.iter().find(|j| j.id == Some(running)).unwrap().name.clone();
        store.state.last_run.insert(running_name, at);
        let mut owner = store.jobs[0].clone();
        owner.id = Some(900);
        owner.name = "owner-job".into();
        owner.agent = "總管".into();
        owner.created_by = None;
        owner.fired_at = None;
        owner.enabled = true;
        store.jobs.push(owner);
        store.save_jobs().unwrap();

        for id in [theirs, fired, running, 900, 12345] {
            let out = store.cancel_self_scheduled("總管", id).unwrap();
            assert!(out.is_err(), "#{id} must be refused, got {out:?}");
        }
        let reloaded = CronStore::load(dir.path()).unwrap();
        for id in [theirs, fired, running, 900] {
            assert!(reloaded.jobs.iter().any(|j| j.id == Some(id)), "#{id} was removed");
        }
    }

    #[test]
    fn a_cancel_checks_against_hand_edits_on_disk() {
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let at = iso("2026-10-25T04:29:00Z");
        store.add_self_scheduled("總管", &wake(at, "要被手改走的")).unwrap();
        let id = self_job_id(&store, "總管", "要被手改走的");
        let path = dir.path().join("cron").join("schedule.yaml");
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, raw.replace("agent: 總管", "agent: 財務")).unwrap();
        assert!(store.cancel_self_scheduled("總管", id).unwrap().is_err());
    }

    #[test]
    fn the_pending_line_lists_only_the_agents_own_waiting_bookings() {
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let at = iso("2026-10-25T04:29:00Z");
        store
            .add_self_scheduled("總管", &wake(at, "範例檢查點（工作進度）"))
            .unwrap();
        store.add_self_scheduled("財務", &wake(at, "財務的")).unwrap();
        let id = self_job_id(&store, "總管", "範例檢查點（工作進度）");
        let line = self_pending_line_at(&dir.path().join("cron"), "總管");
        assert!(line.contains(&format!("#{id} 10/25 12:29")), "{line}");
        assert!(line.contains("範例檢查點"), "{line}");
        assert!(line.contains("[KAGE_UNSCHEDULE: id="), "must say how: {line}");
        assert!(!line.contains("財務的"), "{line}");
        // The running job is not offered for cancellation.
        let name = store.jobs.iter().find(|j| j.id == Some(id)).unwrap().name.clone();
        assert!(format_self_pending(&store.jobs, "總管", Some(&name)).is_empty());
        // Nothing waiting → nothing printed.
        assert!(self_pending_line_at(&dir.path().join("cron"), "旅遊").is_empty());
    }

    #[test]
    fn owner_written_jobs_do_not_count_against_an_agent() {
        // schedule.yaml 裡主人寫的盤中報告不該吃掉 agent 的自排額度。
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        store.jobs.push(CronJob {
            id: Some(99),
            name: "owner-job".into(),
            schedule: Schedule::DailyAt("08:30".into()),
            agent: "財務".into(),
            prompt: "x".into(),
            notify_only: false,
            message: None,
            weekdays: vec![],
            enabled: true,
            created_by: None,
            description: None,
            dispatcher: None,
            model: None,
            effort: None,
            tier: None,
            limit_minutes: None,
            render_model: None,
            maintenance: None,
            pipeline: None,
            worklist: None,
            fired_at: None,
            render_html: false,
            linked: None,
            ack: None,
            picks: Vec::new(),
            requested_by: None,
            wait: Vec::new(),
        });
        assert_eq!(store.pending_self_scheduled("財務"), 0);
    }

    #[test]
    fn empty_data_dir_yields_empty_store() {
        let dir = tempdir().unwrap();
        let store = CronStore::load(dir.path()).unwrap();
        assert!(store.jobs.is_empty());
        assert!(store.state.last_run.is_empty());
    }

    #[test]
    fn loads_minimal_schedule_yaml() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: morning-brief
    schedule: !daily_at "09:00"
    agent: supervisor
    prompt: "morning, give me the brief"
"#,
        )
        .unwrap();
        let store = CronStore::load(dir.path()).unwrap();
        assert_eq!(store.jobs.len(), 1);
        assert_eq!(store.jobs[0].name, "morning-brief");
        assert!(store.jobs[0].enabled);
    }

    #[test]
    fn legacy_schedule_yaml_without_override_fields_still_parses() {
        // A schedule.yaml written before the per-job dispatcher/model fields
        // existed must load with both fields defaulting to None.
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: morning-brief
    schedule: !daily_at "09:00"
    agent: supervisor
    prompt: "morning, give me the brief"
"#,
        )
        .unwrap();
        let store = CronStore::load(dir.path()).unwrap();
        assert_eq!(store.jobs.len(), 1);
        assert!(store.jobs[0].dispatcher.is_none());
        assert!(store.jobs[0].model.is_none());
    }

    #[test]
    fn job_with_override_fields_roundtrips() {
        use crate::config::DispatcherKind;
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: weekly-review
    schedule: !daily_at "22:00"
    agent: supervisor
    prompt: "weekly review"
    dispatcher: codex-app-server
    model: gpt-5-codex
"#,
        )
        .unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        assert_eq!(store.jobs[0].dispatcher, Some(DispatcherKind::CodexAppServer));
        assert_eq!(store.jobs[0].model.as_deref(), Some("gpt-5-codex"));

        // Re-serialize via save_jobs then reload — the override survives.
        store.save_jobs().unwrap();
        let reloaded = CronStore::load(dir.path()).unwrap();
        assert_eq!(reloaded.jobs[0].dispatcher, Some(DispatcherKind::CodexAppServer));
        assert_eq!(reloaded.jobs[0].model.as_deref(), Some("gpt-5-codex"));
    }

    #[test]
    fn maintenance_job_parses_and_roundtrips() {
        // A maintenance job carries no agent/prompt yet must load, keep its
        // spec fields, and survive save_jobs → reload.
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: nightly-maintenance
    schedule: !daily_at "03:00"
    maintenance:
      agents: [財務, 旅遊]
      git_sync: true
      log_rotate_kb: 128
      log_keep_tail_lines: 40
      wake_agent: false
      effort: 4
"#,
        )
        .unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let m = store.jobs[0].maintenance.as_ref().expect("maintenance block");
        assert_eq!(m.agents, vec!["財務".to_string(), "旅遊".to_string()]);
        assert!(m.git_sync);
        assert_eq!(m.log_rotate_kb, 128);
        assert_eq!(m.log_keep_tail_lines, 40);
        assert!(!m.wake_agent);
        assert_eq!(m.effort, 4);

        // Roundtrip through save_jobs.
        store.save_jobs().unwrap();
        let reloaded = CronStore::load(dir.path()).unwrap();
        assert_eq!(reloaded.jobs[0].maintenance, store.jobs[0].maintenance);
    }

    #[test]
    fn maintenance_block_empty_uses_all_defaults() {
        // `maintenance: {}` present but empty → every field defaults.
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: nm\n    schedule: !daily_at \"03:00\"\n    maintenance: {}\n",
        )
        .unwrap();
        let store = CronStore::load(dir.path()).unwrap();
        assert_eq!(
            store.jobs[0].maintenance.as_ref().unwrap(),
            &MaintenanceSpec::default()
        );
    }

    #[test]
    fn legacy_yaml_without_maintenance_leaves_field_none() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: mb\n    schedule: !daily_at \"09:00\"\n    agent: supervisor\n    prompt: p\n",
        )
        .unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        assert!(store.jobs[0].maintenance.is_none());
        // Unset maintenance must not serialize (skip_serializing_if).
        store.save_jobs().unwrap();
        let raw = std::fs::read_to_string(store.root.join("schedule.yaml")).unwrap();
        assert!(!raw.contains("maintenance"), "absent block must not serialize");
    }

    #[test]
    fn render_html_parses_roundtrips_and_defaults_off() {
        // A dispatch job opting into HTML rendering must load with the flag set,
        // survive save_jobs → reload, and a job that omits it defaults to false
        // (and never serializes the flag).
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: 財務月報
    schedule: !monthly_on { day: 1, at: "09:00" }
    agent: 財務
    prompt: "產出本月財務報告"
    render_html: true
  - name: plain
    schedule: !daily_at "09:00"
    agent: supervisor
    prompt: p
"#,
        )
        .unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        assert!(store.jobs[0].render_html, "explicit true parsed");
        assert!(!store.jobs[1].render_html, "absent → default false");

        // Roundtrip: the true survives, and the false job never serializes the flag.
        store.save_jobs().unwrap();
        let raw = std::fs::read_to_string(store.root.join("schedule.yaml")).unwrap();
        assert!(raw.contains("render_html: true"), "true persists");
        assert_eq!(
            raw.matches("render_html").count(),
            1,
            "the default-false job must not serialize render_html"
        );
        let reloaded = CronStore::load(dir.path()).unwrap();
        assert!(reloaded.jobs[0].render_html);
        assert!(!reloaded.jobs[1].render_html);
    }

    #[test]
    fn render_html_conflicts_with_notify_only() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: bad
    schedule: !daily_at "09:00"
    agent: supervisor
    notify_only: true
    message: "hi"
    render_html: true
"#,
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        match err {
            CronError::InvalidJob { name, reason } => {
                assert_eq!(name, "bad");
                assert!(reason.contains("render_html") && reason.contains("notify_only"), "{reason}");
            }
            other => panic!("expected InvalidJob, got {other:?}"),
        }
    }

    #[test]
    fn render_html_conflicts_with_maintenance() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: bad
    schedule: !daily_at "03:00"
    maintenance: {}
    render_html: true
"#,
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        match err {
            CronError::InvalidJob { name, reason } => {
                assert_eq!(name, "bad");
                assert!(reason.contains("render_html") && reason.contains("maintenance"), "{reason}");
            }
            other => panic!("expected InvalidJob, got {other:?}"),
        }
    }

    #[test]
    fn idless_jobs_get_ids_assigned_and_persisted() {
        // A legacy schedule.yaml with no `id` fields: after load every job has
        // an id (1, 2, ...) and the ids are written back so they survive a
        // reload.
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: alpha
    schedule: !daily_at "09:00"
    agent: supervisor
    prompt: a
  - name: beta
    schedule: !daily_at "10:00"
    agent: supervisor
    prompt: b
"#,
        )
        .unwrap();
        let store = CronStore::load(dir.path()).unwrap();
        assert_eq!(store.jobs[0].id, Some(1));
        assert_eq!(store.jobs[1].id, Some(2));
        // Written back: a fresh load sees the same ids and assigns nothing new.
        let raw = std::fs::read_to_string(dir.path().join("cron").join("schedule.yaml")).unwrap();
        assert!(raw.contains("id: 1"));
        assert!(raw.contains("id: 2"));
        let reloaded = CronStore::load(dir.path()).unwrap();
        assert_eq!(reloaded.jobs[0].id, Some(1));
        assert_eq!(reloaded.jobs[1].id, Some(2));
    }

    #[test]
    fn partial_ids_backfill_without_collision() {
        // One job already pins id: 5. Idless jobs must skip past it
        // (max + 1 = 6, 7), never reusing 5 or colliding.
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: first
    schedule: !daily_at "09:00"
    agent: supervisor
    prompt: a
  - name: pinned
    id: 5
    schedule: !daily_at "10:00"
    agent: supervisor
    prompt: b
  - name: third
    schedule: !daily_at "11:00"
    agent: supervisor
    prompt: c
"#,
        )
        .unwrap();
        let store = CronStore::load(dir.path()).unwrap();
        assert_eq!(store.jobs[1].id, Some(5), "explicit id preserved");
        assert_eq!(store.jobs[0].id, Some(6));
        assert_eq!(store.jobs[2].id, Some(7));
        // All ids unique.
        let mut ids: Vec<u32> = store.jobs.iter().map(|j| j.id.unwrap()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 3);
    }

    #[test]
    fn duplicate_explicit_ids_error() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: one
    id: 3
    schedule: !daily_at "09:00"
    agent: supervisor
    prompt: a
  - name: two
    id: 3
    schedule: !daily_at "10:00"
    agent: supervisor
    prompt: b
"#,
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        match err {
            CronError::DuplicateId { id, first, second } => {
                assert_eq!(id, 3);
                assert_eq!(first, "one");
                assert_eq!(second, "two");
            }
            other => panic!("expected DuplicateId, got {other:?}"),
        }
    }

    #[test]
    fn reload_jobs_backfills_ids_for_newly_edited_yaml() {
        // The hot-reload path (used by /joblist 🔄 重新載入 and /job) must run
        // the same id back-fill as load(), else a hand-edited job stays idless.
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: alpha
    schedule: !daily_at "09:00"
    agent: supervisor
    prompt: a
"#,
        )
        .unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        assert_eq!(store.jobs[0].id, Some(1));
        // Simulate an operator hand-editing schedule.yaml to add a second job
        // without an id.
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: alpha
    id: 1
    schedule: !daily_at "09:00"
    agent: supervisor
    prompt: a
  - name: gamma
    schedule: !daily_at "12:00"
    agent: supervisor
    prompt: g
"#,
        )
        .unwrap();
        store.reload_jobs().unwrap();
        assert_eq!(store.jobs.len(), 2);
        assert_eq!(store.jobs[0].id, Some(1));
        assert_eq!(store.jobs[1].id, Some(2), "reload back-fills the new job");
        // Persisted so a subsequent load is stable.
        let reloaded = CronStore::load(dir.path()).unwrap();
        assert_eq!(reloaded.jobs[1].id, Some(2));
    }

    #[test]
    fn plan_job_dispatchers_splits_valid_and_half_specs() {
        use crate::config::DispatcherKind;
        let mk = |name: &str, d: Option<DispatcherKind>, m: Option<&str>| CronJob {
            id: None,
            name: name.into(),
            schedule: Schedule::IntervalSeconds(60),
            agent: "supervisor".into(),
            prompt: "p".into(),
            notify_only: false,
            message: None,
            weekdays: vec![],
            enabled: true,
            created_by: None,
            description: None,
            dispatcher: d,
            effort: None,
            tier: None,
            limit_minutes: None,
            render_model: None,
            model: m.map(|s| s.to_string()),
            maintenance: None,
            pipeline: None,
            worklist: None,
            fired_at: None,
            render_html: false,
            linked: None,
            ack: None,
            picks: Vec::new(),
            requested_by: None,
            wait: Vec::new(),
        };
        let jobs = vec![
            mk("both", Some(DispatcherKind::Claude), Some("fable")),
            mk("dispatcher-only", Some(DispatcherKind::Gemini), None),
            mk("model-only", None, Some("gpt-5")),
            mk("neither", None, None),
            mk("same", None, Some("same")),
            mk("same-elsewhere", Some(DispatcherKind::Codex), Some("same")),
        ];
        let (specs, warnings) = plan_job_dispatchers(&jobs);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].job_name, "both");
        assert_eq!(specs[0].dispatcher, DispatcherKind::Claude);
        assert_eq!(specs[0].model, "fable");
        // dispatcher-only + model-only each warn; neither is silent. `same` is
        // whole by itself; a dispatcher beside it is said to mean nothing.
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings[2].contains("same-elsewhere") && warnings[2].contains("ignored"), "{warnings:?}");
    }

    #[test]
    fn job_model_display_covers_all_variants() {
        use crate::config::DispatcherKind;
        let mk = |d: Option<DispatcherKind>, m: Option<&str>| CronJob {
            id: Some(1),
            name: "j".into(),
            schedule: Schedule::IntervalSeconds(60),
            agent: "finance".into(),
            prompt: "p".into(),
            notify_only: false,
            message: None,
            weekdays: vec![],
            enabled: true,
            created_by: None,
            description: None,
            dispatcher: d,
            effort: None,
            tier: None,
            limit_minutes: None,
            render_model: None,
            model: m.map(|s| s.to_string()),
            maintenance: None,
            pipeline: None,
            worklist: None,
            fired_at: None,
            render_html: false,
            linked: None,
            ack: None,
            picks: Vec::new(),
            requested_by: None,
            wait: Vec::new(),
        };

        // Per-job override → the override, tagged with its dispatcher.
        let with_override = mk(Some(DispatcherKind::CodexAppServer), Some("gpt-5.5"));
        let s = job_model_display(&with_override, "opus");
        assert!(s.contains("gpt-5.5") && s.contains("job 指定") && s.contains("codex-app-server"), "{s}");

        // No override → inherits the agent's current model.
        let inherit = mk(None, None);
        let s = job_model_display(&inherit, "opus");
        assert!(s.contains("opus") && s.contains("繼承 finance"), "{s}");

        // Half-spec (model without dispatcher) is ignored → inherit.
        let half = mk(None, Some("gpt-5"));
        let s = job_model_display(&half, "opus");
        assert!(s.contains("繼承"), "half-spec must fall back to inherit: {s}");

        // `same` is the agent's model, whatever dispatcher stands beside it.
        let same = mk(Some(DispatcherKind::Codex), Some("same"));
        let s = job_model_display(&same, "opus");
        assert!(s.contains("opus") && s.contains("繼承 finance") && !s.contains("same"), "{s}");

        // notify_only → no LLM at all.
        let mut notify = mk(None, None);
        notify.notify_only = true;
        assert!(job_model_display(&notify, "opus").contains("純通知"));

        // Maintenance job → per-agent models.
        let mut maint = mk(None, None);
        maint.maintenance = Some(crate::cron::maintenance::MaintenanceSpec::default());
        assert!(job_model_display(&maint, "opus").contains("各 agent"));

        // Per-job effort rides on the model line when set and valid.
        let mut with_effort = mk(Some(DispatcherKind::Claude), Some("opus"));
        with_effort.effort = Some(5);
        let s = job_model_display(&with_effort, "fable");
        assert!(s.contains("effort 5"), "{s}");
        // Out-of-range effort is not displayed (and is ignored at fire time).
        with_effort.effort = Some(9);
        assert!(!job_model_display(&with_effort, "fable").contains("effort"));
    }

    #[test]
    fn effective_effort_prefers_valid_job_tier_else_default() {
        use crate::bot::effort::EffortLevel;
        let mut job = CronJob {
            id: Some(1),
            name: "j".into(),
            schedule: Schedule::IntervalSeconds(60),
            agent: "finance".into(),
            prompt: "p".into(),
            notify_only: false,
            message: None,
            weekdays: vec![],
            enabled: true,
            created_by: None,
            description: None,
            dispatcher: None,
            model: None,
            effort: None,
            tier: None,
            limit_minutes: None,
            render_model: None,
            maintenance: None,
            pipeline: None,
            worklist: None,
            fired_at: None,
            render_html: false,
            linked: None,
            ack: None,
            picks: Vec::new(),
            requested_by: None,
            wait: Vec::new(),
        };
        // Absent → scheduler default.
        assert_eq!(effective_effort(&job, EffortLevel::L3), EffortLevel::L3);
        // Valid per-job tier wins.
        job.effort = Some(5);
        assert_eq!(effective_effort(&job, EffortLevel::L3), EffortLevel::L5);
        // Out-of-range falls back to the default instead of panicking.
        job.effort = Some(0);
        assert_eq!(effective_effort(&job, EffortLevel::L3), EffortLevel::L3);
        job.effort = Some(6);
        assert_eq!(effective_effort(&job, EffortLevel::L3), EffortLevel::L3);
    }

    #[test]
    fn pipeline_job_parses_and_roundtrips() {
        use crate::config::DispatcherKind;
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: 夜間摘要三審
    schedule: !daily_at "00:30"
    agent: 財務
    pipeline:
      stages:
        - dispatcher: claude
          model: opus
          effort: 5
          prompt: 初篩指示
        - dispatcher: codex-app-server
          model: gpt-5.6-sol
          prompt: 審查指示
        - dispatcher: claude
          model: latest
          prompt: 終審指示
"#,
        )
        .unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let pipe = store.jobs[0].pipeline.as_ref().expect("pipeline block");
        assert_eq!(pipe.stages.len(), 3);
        assert_eq!(pipe.stages[0].dispatcher, Some(DispatcherKind::Claude));
        assert_eq!(pipe.stages[0].model.as_deref(), Some("opus"));
        assert_eq!(pipe.stages[0].effort, Some(5));
        assert_eq!(pipe.stages[1].dispatcher, Some(DispatcherKind::CodexAppServer));
        assert_eq!(pipe.stages[1].model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(pipe.stages[2].model.as_deref(), Some("latest"));

        // Roundtrip through save_jobs → reload.
        store.save_jobs().unwrap();
        let reloaded = CronStore::load(dir.path()).unwrap();
        assert_eq!(reloaded.jobs[0].pipeline, store.jobs[0].pipeline);
    }

    #[test]
    fn legacy_yaml_without_pipeline_leaves_field_none_and_absent() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: mb\n    schedule: !daily_at \"09:00\"\n    agent: supervisor\n    prompt: p\n",
        )
        .unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        assert!(store.jobs[0].pipeline.is_none());
        store.save_jobs().unwrap();
        let raw = std::fs::read_to_string(store.root.join("schedule.yaml")).unwrap();
        assert!(!raw.contains("pipeline"), "absent block must not serialize");
    }

    #[test]
    fn pipeline_rejects_empty_stages() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: p\n    schedule: !daily_at \"00:30\"\n    agent: 財務\n    pipeline:\n      stages: []\n",
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        assert!(matches!(err, CronError::InvalidJob { .. }), "{err:?}");
    }

    #[test]
    fn pipeline_rejects_empty_stage_prompt() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: p\n    schedule: !daily_at \"00:30\"\n    agent: 財務\n    pipeline:\n      stages:\n        - prompt: \"  \"\n",
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        assert!(matches!(err, CronError::InvalidJob { .. }), "{err:?}");
    }

    #[test]
    fn pipeline_and_maintenance_are_mutually_exclusive() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: p\n    schedule: !daily_at \"00:30\"\n    agent: 財務\n    maintenance: {}\n    pipeline:\n      stages:\n        - prompt: x\n",
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        assert!(matches!(err, CronError::InvalidJob { .. }), "{err:?}");
    }

    #[test]
    fn pipeline_cannot_be_notify_only() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: p\n    schedule: !daily_at \"00:30\"\n    agent: 財務\n    notify_only: true\n    pipeline:\n      stages:\n        - prompt: x\n",
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        assert!(matches!(err, CronError::InvalidJob { .. }), "{err:?}");
    }

    fn load_yaml(body: &str) -> Result<CronStore, CronError> {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(dir.path().join("cron").join("schedule.yaml"), body).unwrap();
        CronStore::load(dir.path())
    }

    #[test]
    fn worklist_job_parses_without_a_prompt_and_roundtrips() {
        let store = load_yaml(
            "version: 1\njobs:\n  - name: 夜班\n    schedule: !once_at \"2026-10-26T00:05:00+08:00\"\n    agent: 總管\n    worklist:\n      file: night/list.json\n      deadline: \"07:00\"\n",
        )
        .unwrap();
        let wl = store.jobs[0].worklist.as_ref().expect("worklist block");
        assert_eq!(wl.file, "night/list.json");
        assert_eq!(wl.retries(), 2);
        let raw = serde_yaml::to_string(&store.jobs[0]).unwrap();
        assert!(raw.contains("worklist:"), "{raw}");
        let legacy = load_yaml(
            "version: 1\njobs:\n  - name: j\n    schedule: !daily_at \"09:00\"\n    agent: 財務\n    prompt: hi\n",
        )
        .unwrap();
        assert!(legacy.jobs[0].worklist.is_none());
        assert!(!serde_yaml::to_string(&legacy.jobs[0]).unwrap().contains("worklist"));
    }

    #[test]
    fn worklist_job_validation() {
        let base = "version: 1\njobs:\n  - name: w\n    schedule: !daily_at \"00:05\"\n";
        for (extra, why) in [
            ("    worklist:\n      file: l.json\n", "沒有 agent"),
            ("    agent: 總管\n    worklist:\n      file: \" \"\n", "沒有檔案"),
            ("    agent: 總管\n    worklist:\n      file: l.json\n      deadline: 七點\n", "截止不是 HH:MM"),
            ("    agent: 總管\n    notify_only: true\n    worklist:\n      file: l.json\n", "跟 notify_only 混用"),
            ("    agent: 總管\n    maintenance: {}\n    worklist:\n      file: l.json\n", "跟 maintenance 混用"),
            ("    agent: 總管\n    pipeline:\n      stages:\n        - prompt: x\n    worklist:\n      file: l.json\n", "跟 pipeline 混用"),
        ] {
            let err = load_yaml(&format!("{base}{extra}")).err();
            assert!(matches!(err, Some(CronError::InvalidJob { .. })), "{why} 應該被擋：{err:?}");
        }
    }

    #[test]
    fn job_model_display_pipeline_shows_stage_chain() {
        use crate::config::DispatcherKind;
        let stage = |m: Option<&str>| PipelineStage {
            dispatcher: m.map(|_| DispatcherKind::Claude),
            model: m.map(|s| s.to_string()),
            effort: None,
            prompt: "p".into(),
        };
        let mut job = CronJob {
            id: Some(1),
            name: "三審".into(),
            schedule: Schedule::DailyAt("00:30".into()),
            agent: "財務".into(),
            prompt: String::new(),
            notify_only: false,
            message: None,
            weekdays: vec![],
            enabled: true,
            created_by: None,
            description: None,
            dispatcher: None,
            model: None,
            effort: None,
            tier: None,
            limit_minutes: None,
            render_model: None,
            maintenance: None,
            pipeline: Some(PipelineSpec {
                stages: vec![stage(Some("opus")), stage(Some("gpt-5.6-sol")), stage(None)],
            }),
            worklist: None,
            fired_at: None,
            render_html: false,
            linked: None,
            ack: None,
            picks: Vec::new(),
            requested_by: None,
            wait: Vec::new(),
        };
        // Stage without a model falls back to the inherited agent label.
        let s = job_model_display(&job, "sonnet");
        assert_eq!(s, "pipeline: opus → gpt-5.6-sol → sonnet");
        // Sanity: single-stage chain.
        job.pipeline = Some(PipelineSpec { stages: vec![stage(Some("fable"))] });
        assert_eq!(job_model_display(&job, "opus"), "pipeline: fable");
    }

    #[test]
    fn rejects_empty_name() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: ""
    schedule: !interval_seconds 60
    agent: supervisor
    prompt: "x"
"#,
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        assert!(matches!(err, CronError::InvalidJob { .. }));
    }

    #[test]
    fn rejects_zero_interval() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: x
    schedule: !interval_seconds 0
    agent: supervisor
    prompt: "x"
"#,
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        assert!(matches!(err, CronError::InvalidJob { .. }));
    }

    #[test]
    fn rejects_bad_daily_at() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            r#"version: 1
jobs:
  - name: x
    schedule: !daily_at "noon"
    agent: supervisor
    prompt: "x"
"#,
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        assert!(matches!(err, CronError::InvalidJob { .. }));
    }

    #[test]
    fn save_state_roundtrip() {
        let dir = tempdir().unwrap();
        let mut store = CronStore {
            root: dir.path().join("cron"),
            jobs: vec![],
            state: CronState::default(),
            schedule_fingerprint: 0,
        };
        store.state.last_run.insert(
            "x".into(),
            iso("2026-05-16T01:00:00Z"),
        );
        store.save_state().unwrap();
        let reloaded = CronStore::load(dir.path()).unwrap();
        assert_eq!(
            reloaded.state.last_run.get("x").copied(),
            Some(iso("2026-05-16T01:00:00Z"))
        );
    }

    #[test]
    fn interval_next_fire_with_no_history_is_now_plus_interval() {
        let now = iso("2026-05-16T05:00:00Z");
        let nxt = next_fire(&Schedule::IntervalSeconds(1800), None, now);
        assert_eq!(nxt, iso("2026-05-16T05:30:00Z"));
    }

    #[test]
    fn interval_next_fire_extends_from_last_run() {
        let now = iso("2026-05-16T05:00:00Z");
        let last = iso("2026-05-16T04:50:00Z");
        let nxt = next_fire(&Schedule::IntervalSeconds(1800), Some(last), now);
        assert_eq!(nxt, iso("2026-05-16T05:20:00Z"));
    }

    #[test]
    fn interval_next_fire_clamps_to_now_when_behind() {
        // Process was off for 2 hours; next fire = now, not 04:50+30=05:20.
        let now = iso("2026-05-16T06:00:00Z");
        let last = iso("2026-05-16T04:50:00Z");
        let nxt = next_fire(&Schedule::IntervalSeconds(1800), Some(last), now);
        assert_eq!(nxt, now);
    }

    #[test]
    fn daily_at_picks_today_when_still_ahead() {
        // 05:00 UTC == 13:00 Taipei. 14:00 slot is later today.
        let now = iso("2026-05-16T05:00:00Z");
        let nxt = next_fire(&Schedule::DailyAt("14:00".to_string()), None, now);
        // 14:00 Taipei = 06:00 UTC.
        assert_eq!(nxt, iso("2026-05-16T06:00:00Z"));
    }

    #[test]
    fn daily_at_rolls_to_tomorrow_after_slot() {
        // 05:00 UTC == 13:00 Taipei. 09:00 slot already passed today.
        let now = iso("2026-05-16T05:00:00Z");
        let nxt = next_fire(&Schedule::DailyAt("09:00".to_string()), None, now);
        // 09:00 Taipei tomorrow = 01:00 UTC tomorrow.
        assert_eq!(nxt, iso("2026-05-17T01:00:00Z"));
    }

    #[test]
    fn daily_at_skips_today_if_already_ran_today() {
        // 13:00 Taipei is the slot. Last run = 02:00 UTC today (10:00 Taipei
        // today, after the 09:00 slot fired).
        let now = iso("2026-05-16T03:00:00Z");
        let last = Some(iso("2026-05-16T01:30:00Z"));
        let nxt = next_fire(&Schedule::DailyAt("09:00".to_string()), last, now);
        // Should be tomorrow's slot: 09:00 Taipei = 01:00 UTC.
        assert_eq!(nxt, iso("2026-05-17T01:00:00Z"));
    }

    #[test]
    fn next_due_fires_when_slot_passed_today() {
        // Regression: next_fire always returns a future time so `due <= now`
        // in the scheduler loop was never true. next_due must detect the
        // missed today-slot and return it directly so the scheduler fires.
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        let now = iso("2026-06-29T01:11:00Z");
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: mw\n    schedule: !daily_at \"09:10\"\n    weekdays: [1,2,3,4,5]\n    agent: 財務\n    enabled: true\n    prompt: check\n",
        )
        .unwrap();
        let store = CronStore::load(dir.path()).unwrap();
        let job = &store.jobs[0];
        let due = store.next_due(job, now).expect("should be due");
        // Should return today's slot (01:10 UTC), not tomorrow's.
        assert_eq!(due, iso("2026-06-29T01:10:00Z"));
        assert!(due <= now, "due must be <= now so scheduler fires immediately");
    }

    #[test]
    fn next_due_skips_today_after_firing() {
        // After a successful run, next_due should NOT re-fire today.
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        let now = iso("2026-06-29T01:15:00Z"); // Monday 09:15 Taipei
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: mw\n    schedule: !daily_at \"09:10\"\n    weekdays: [1,2,3,4,5]\n    agent: 財務\n    enabled: true\n    prompt: check\n",
        )
        .unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        // Simulate that the job already ran today at 01:11 UTC (09:11 Taipei).
        store.state.last_run.insert("mw".into(), iso("2026-06-29T01:11:00Z"));
        let job = &store.jobs[0];
        let due = store.next_due(job, now).expect("should return next occurrence");
        // Must be tomorrow, not today.
        assert!(due > now, "should schedule for tomorrow after today's run");
        assert_eq!(due, iso("2026-06-30T01:10:00Z"));
    }

    #[test]
    fn weekday_filter_skips_weekend_for_daily_job() {
        let now = iso("2026-06-26T06:00:00Z");
        let next = next_fire_on_weekdays(
            &Schedule::DailyAt("09:10".into()),
            None,
            now,
            &[1, 2, 3, 4, 5],
        );
        assert_eq!(next, iso("2026-06-29T01:10:00Z"));
    }

    // ---- MonthlyOn ----

    fn monthly(day: u32, at: &str) -> Schedule {
        Schedule::MonthlyOn { day, at: at.into() }
    }

    #[test]
    fn monthly_on_general_month_picks_the_day() {
        // day 11 @ 04:30 Taipei; now is the 5th → this month's 11th.
        let now = iso("2026-03-05T00:00:00Z");
        let nxt = next_fire(&monthly(11, "04:30"), None, now);
        // 04:30 Taipei == 20:30 UTC the previous day.
        assert_eq!(nxt, iso("2026-03-10T20:30:00Z"));
    }

    #[test]
    fn monthly_on_day31_february_non_leap_clamps_to_28() {
        // 2026 is not a leap year → Feb has 28 days → clamp 31 → 28.
        let now = iso("2026-02-01T00:00:00Z");
        let nxt = next_fire(&monthly(31, "04:30"), None, now);
        assert_eq!(nxt, iso("2026-02-27T20:30:00Z")); // Feb 28 04:30 Taipei
    }

    #[test]
    fn monthly_on_day31_february_leap_clamps_to_29() {
        // 2028 is a leap year → Feb has 29 days → clamp 31 → 29.
        let now = iso("2028-02-01T00:00:00Z");
        let nxt = next_fire(&monthly(31, "04:30"), None, now);
        assert_eq!(nxt, iso("2028-02-28T20:30:00Z")); // Feb 29 04:30 Taipei
    }

    #[test]
    fn monthly_on_day31_thirty_day_month_clamps_to_30() {
        // April has 30 days → clamp 31 → 30 (run a day early, don't skip).
        let now = iso("2026-04-01T00:00:00Z");
        let nxt = next_fire(&monthly(31, "04:30"), None, now);
        assert_eq!(nxt, iso("2026-04-29T20:30:00Z")); // Apr 30 04:30 Taipei
    }

    #[test]
    fn monthly_on_after_this_month_fire_rolls_to_next_month() {
        // Already ran this month (last_run in March) → next is April.
        let now = iso("2026-03-15T00:00:00Z");
        let last = Some(iso("2026-03-10T20:30:00Z")); // March 11 04:30 fire
        let nxt = next_fire(&monthly(11, "04:30"), last, now);
        assert_eq!(nxt, iso("2026-04-10T20:30:00Z"));
    }

    #[test]
    fn monthly_on_crosses_year_boundary() {
        let now = iso("2026-12-20T00:00:00Z"); // after Dec 11 slot
        let nxt = next_fire(&monthly(11, "04:30"), None, now);
        assert_eq!(nxt, iso("2027-01-10T20:30:00Z")); // Jan 11 2027 04:30 Taipei
    }

    fn load_one_job(yaml: &str) -> CronStore {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(dir.path().join("cron").join("schedule.yaml"), yaml).unwrap();
        // Leak the tempdir so the store's root stays valid for the test body.
        let store = CronStore::load(dir.path()).unwrap();
        std::mem::forget(dir);
        store
    }

    fn load_one_job_at(yaml: &str, now: DateTime<Utc>) -> CronStore {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(dir.path().join("cron").join("schedule.yaml"), yaml).unwrap();
        let store = CronStore::load_at(dir.path(), now).unwrap();
        std::mem::forget(dir);
        store
    }

    #[test]
    fn monthly_on_next_due_fires_missed_slot_this_month() {
        let store = load_one_job(
            "version: 1\njobs:\n  - name: monthly-report\n    schedule: !monthly_on { day: 11, at: \"04:30\" }\n    agent: 財務\n    prompt: 月報\n",
        );
        let job = &store.jobs[0];
        let now = iso("2026-03-11T00:00:00Z");
        let due = store.next_due(job, now).expect("should be due");
        assert_eq!(due, iso("2026-03-10T20:30:00Z"));
        assert!(due <= now, "past-due monthly slot fires immediately");
    }

    #[test]
    fn monthly_on_next_due_skips_after_running_this_month() {
        let mut store = load_one_job(
            "version: 1\njobs:\n  - name: monthly-report\n    schedule: !monthly_on { day: 11, at: \"04:30\" }\n    agent: 財務\n    prompt: 月報\n",
        );
        store
            .state
            .last_run
            .insert("monthly-report".into(), iso("2026-03-10T20:31:00Z"));
        let now = iso("2026-03-11T00:00:00Z");
        let job = &store.jobs[0];
        let due = store.next_due(job, now).expect("next month");
        assert_eq!(due, iso("2026-04-10T20:30:00Z"));
        assert!(due > now);
    }

    #[test]
    fn monthly_on_rejects_weekdays_combo() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: bad\n    schedule: !monthly_on { day: 11, at: \"04:30\" }\n    weekdays: [1, 2]\n    agent: 財務\n    prompt: x\n",
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        assert!(matches!(err, CronError::InvalidJob { .. }), "{err:?}");
    }

    #[test]
    fn monthly_on_rejects_out_of_range_day() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: bad\n    schedule: !monthly_on { day: 32, at: \"04:30\" }\n    agent: 財務\n    prompt: x\n",
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        assert!(matches!(err, CronError::InvalidJob { .. }), "{err:?}");
    }

    #[test]
    fn monthly_on_roundtrips_through_save_jobs() {
        let mut store = load_one_job(
            "version: 1\njobs:\n  - name: monthly-report\n    schedule: !monthly_on { day: 11, at: \"04:30\" }\n    agent: 財務\n    prompt: 月報\n",
        );
        store.save_jobs().unwrap();
        let reloaded = CronStore::load(store.root.parent().unwrap()).unwrap();
        match &reloaded.jobs[0].schedule {
            Schedule::MonthlyOn { day, at } => {
                assert_eq!(*day, 11);
                assert_eq!(at, "04:30");
            }
            other => panic!("expected MonthlyOn, got {other:?}"),
        }
    }

    // ---- OnceAt ----

    #[test]
    fn once_at_future_schedules_at_target() {
        let store = load_one_job(
            "version: 1\njobs:\n  - name: followup-x\n    schedule: !once_at \"2026-08-15T04:30\"\n    agent: 財務\n    prompt: 補查\n",
        );
        let job = &store.jobs[0];
        let now = iso("2026-07-01T00:00:00Z");
        let due = store.next_due(job, now).expect("future once fires later");
        assert_eq!(due, iso("2026-08-14T20:30:00Z"));
        assert!(due > now);
    }

    #[test]
    fn once_at_past_unfired_fires_immediately() {
        let store = load_one_job(
            "version: 1\njobs:\n  - name: followup-x\n    schedule: !once_at \"2026-06-01T04:30\"\n    agent: 財務\n    prompt: 補查\n",
        );
        let job = &store.jobs[0];
        let now = iso("2026-07-01T00:00:00Z"); // target already in the past
        let due = store.next_due(job, now).expect("past unfired → catch-up");
        assert_eq!(due, iso("2026-05-31T20:30:00Z"));
        assert!(due <= now, "past target fires immediately");
    }

    #[test]
    fn once_at_fired_is_not_rescheduled() {
        // The retired shape written by the scheduler: enabled=false + fired_at.
        let store = load_one_job_at(
            "version: 1\njobs:\n  - name: followup-x\n    schedule: !once_at \"2026-06-01T04:30\"\n    agent: 財務\n    prompt: 補查\n    enabled: false\n    fired_at: \"2026-06-01T04:30:05+08:00\"\n",
            iso("2026-06-01T00:00:00Z"),
        );
        let job = &store.jobs[0];
        let now = iso("2026-07-01T00:00:00Z");
        assert!(store.next_due(job, now).is_none(), "spent once_at never reschedules");
    }

    #[test]
    fn once_at_fired_but_still_enabled_guard_returns_none() {
        // Belt-and-braces: a present fired_at blocks re-firing even if the job
        // somehow stayed enabled.
        let store = load_one_job_at(
            "version: 1\njobs:\n  - name: followup-x\n    schedule: !once_at \"2026-06-01T04:30\"\n    agent: 財務\n    prompt: 補查\n    fired_at: \"2026-06-01T04:30:05+08:00\"\n",
            iso("2026-06-01T00:00:00Z"),
        );
        let job = &store.jobs[0];
        let now = iso("2026-07-01T00:00:00Z");
        assert!(store.next_due(job, now).is_none());
    }

    #[test]
    fn once_at_accepts_both_time_formats_as_same_instant() {
        let a = parse_once_at("2026-08-15T04:30").unwrap();
        let b = parse_once_at("2026-08-15T04:30:00+08:00").unwrap();
        let c = parse_once_at("2026-08-15T04:30:00").unwrap();
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(a, iso("2026-08-14T20:30:00Z"));
    }

    #[test]
    fn once_at_rejects_weekdays_combo() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: bad\n    schedule: !once_at \"2026-08-15T04:30\"\n    weekdays: [1]\n    agent: 財務\n    prompt: x\n",
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        assert!(matches!(err, CronError::InvalidJob { .. }), "{err:?}");
    }

    #[test]
    fn once_at_rejects_unparseable_time() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - name: bad\n    schedule: !once_at \"not-a-date\"\n    agent: 財務\n    prompt: x\n",
        )
        .unwrap();
        let err = CronStore::load(dir.path()).unwrap_err();
        assert!(matches!(err, CronError::InvalidJob { .. }), "{err:?}");
    }

    #[test]
    fn once_at_roundtrips_both_time_formats_and_fired_at() {
        let frozen = iso("2026-08-15T00:00:00Z");
        let mut store = load_one_job_at(
            "version: 1\njobs:\n  - name: plain\n    schedule: !once_at \"2026-08-15T04:30\"\n    agent: 財務\n    prompt: 補查\n  - name: offset\n    schedule: !once_at \"2026-08-15T04:30:00+08:00\"\n    agent: 財務\n    prompt: 補查\n    enabled: false\n    fired_at: \"2026-08-15T04:30:02+08:00\"\n",
            frozen,
        );
        store.save_jobs().unwrap();
        let reloaded = CronStore::load_at(store.root.parent().unwrap(), frozen).unwrap();
        match &reloaded.jobs[0].schedule {
            Schedule::OnceAt(s) => assert_eq!(s, "2026-08-15T04:30"),
            other => panic!("expected OnceAt, got {other:?}"),
        }
        match &reloaded.jobs[1].schedule {
            Schedule::OnceAt(s) => assert_eq!(s, "2026-08-15T04:30:00+08:00"),
            other => panic!("expected OnceAt, got {other:?}"),
        }
        // Unfired job keeps fired_at absent; fired job keeps its stamp.
        assert!(reloaded.jobs[0].fired_at.is_none());
        assert_eq!(
            reloaded.jobs[1].fired_at.as_deref(),
            Some("2026-08-15T04:30:02+08:00")
        );
        assert!(!reloaded.jobs[1].enabled);
    }

    #[test]
    fn a_self_booked_question_keeps_its_options_on_the_job() {
        let dir = tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let mut req = wake(iso("2026-11-16T01:00:00Z"), "退款收到了嗎？");
        req.notify_only = true;
        req.picks = vec!["收到了".to_string(), "還沒".to_string()];
        assert!(store.add_self_scheduled("財務", &req).unwrap());
        let reloaded = CronStore::load(dir.path()).unwrap();
        let job = reloaded.jobs.iter().find(|j| j.agent == "財務").unwrap();
        assert_eq!(job.picks, req.picks);
        assert!(ack::wants_buttons(job));

        let plain = wake(iso("2026-11-17T01:00:00Z"), "重查");
        assert!(store.add_self_scheduled("財務", &plain).unwrap());
        assert!(store.jobs.last().unwrap().picks.is_empty());
    }

    #[test]
    fn modify_by_id_changes_one_live_job_and_persists() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron").join("schedule.yaml"),
            "version: 1\njobs:\n  - id: 4\n    name: a\n    schedule: !once_at \"2030-01-01T09:00\"\n    agent: 總管\n    notify_only: true\n    message: m\n  - id: 5\n    name: b\n    schedule: !once_at \"2030-01-01T09:00\"\n    agent: 總管\n    notify_only: true\n    message: m\n",
        )
        .unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let t = iso("2030-01-01T01:00:00Z");
        assert_eq!(store.modify_by_id(5, |j| j.ack = Some(ack::on_posted(9, t))).unwrap(), Some(()));
        assert_eq!(store.modify_by_id(77, |_| ()).unwrap(), None);
        let reloaded = CronStore::load(dir.path()).unwrap();
        assert!(reloaded.jobs.iter().find(|j| j.id == Some(4)).unwrap().ack.is_none());
        assert_eq!(reloaded.jobs.iter().find(|j| j.id == Some(5)).unwrap().ack.as_ref().unwrap().message_id, Some(9));
    }

    #[test]
    fn retire_once_disables_stamps_and_persists() {
        let mut store = load_one_job(
            "version: 1\njobs:\n  - name: followup-x\n    schedule: !once_at \"2026-06-01T04:30\"\n    agent: 財務\n    prompt: 補查\n",
        );
        assert!(store.jobs[0].enabled);
        // A real-clock stamp: retire_once sweeps with the real clock, and a
        // stamp older than DONE_RETENTION would be archived on the spot
        // (that path has its own test).
        let stamp = Utc::now().with_timezone(&taipei_offset()).to_rfc3339();
        store.retire_once("followup-x", stamp.clone()).unwrap();
        assert!(!store.jobs[0].enabled);
        assert_eq!(store.jobs[0].fired_at.as_deref(), Some(stamp.as_str()));
        // Persisted: a fresh load sees the retired shape → never reschedules.
        let reloaded = CronStore::load(store.root.parent().unwrap()).unwrap();
        assert!(!reloaded.jobs[0].enabled);
        assert_eq!(reloaded.jobs[0].fired_at.as_deref(), Some(stamp.as_str()));
        let now = iso("2026-07-01T00:00:00Z");
        assert!(reloaded.next_due(&reloaded.jobs[0], now).is_none());
    }


    /// Two jobs with explicit ids so `load` does not need to back-fill and
    /// rewrite the file — the disk copy stays byte-identical to this string.
    const TWO_JOBS_YAML: &str = "version: 1\njobs:\n- id: 1\n  name: keep-me\n  schedule: !daily_at '12:00'\n  agent: 財務\n  prompt: x\n- id: 2\n  name: retire-me\n  schedule: !once_at '2026-06-01T04:30'\n  agent: 財務\n  prompt: y\n";

    /// Simulate a manual configuration edit made outside the running store.
    const TWO_JOBS_KEEP_ME_DISABLED: &str = "version: 1\njobs:\n- id: 1\n  name: keep-me\n  schedule: !daily_at '12:00'\n  agent: 財務\n  prompt: x\n  enabled: false\n- id: 2\n  name: retire-me\n  schedule: !once_at '2026-06-01T04:30'\n  agent: 財務\n  prompt: y\n";

    fn hand_edit(store: &CronStore, new_contents: &str) {
        std::fs::write(store.root.join("schedule.yaml"), new_contents).unwrap();
    }

    fn reload_from_disk(store: &CronStore) -> CronStore {
        CronStore::load(store.root.parent().unwrap()).unwrap()
    }

    #[test]
    fn is_disk_dirty_tracks_external_edits() {
        let mut store = load_one_job(TWO_JOBS_YAML);
        assert!(!store.is_disk_dirty(), "freshly loaded store must be clean");

        hand_edit(&store, TWO_JOBS_KEEP_ME_DISABLED);
        assert!(store.is_disk_dirty(), "hand-edit behind the store's back must be seen");

        store.reload_jobs().unwrap();
        assert!(!store.is_disk_dirty(), "reload_jobs must re-align with disk");
        assert!(!store.jobs[0].enabled, "reload must have picked up the hand-edit");

        store.jobs[0].enabled = true;
        store.save_jobs().unwrap();
        assert!(!store.is_disk_dirty(), "our own save must count as aligned");
    }

    #[test]
    fn external_edit_survives_add_self_scheduled() {
        let mut store = load_one_job(TWO_JOBS_YAML);
        hand_edit(&store, TWO_JOBS_KEEP_ME_DISABLED);

        let at = iso("2026-09-01T02:00:00Z");
        assert!(store.add_self_scheduled("財務", &wake(at, "追蹤")).unwrap());

        let reloaded = reload_from_disk(&store);
        let keep = reloaded.jobs.iter().find(|j| j.name == "keep-me").unwrap();
        assert!(
            !keep.enabled,
            "operator's hand-disable must survive a self-scheduled add"
        );
        assert!(
            reloaded
                .jobs
                .iter()
                .any(|j| j.created_by.as_deref() == Some(SELF_SCHEDULE_AUTHOR)),
            "the new self-scheduled job must also be persisted"
        );
    }

    #[test]
    fn external_edit_survives_retire_once() {
        let mut store = load_one_job(TWO_JOBS_YAML);
        hand_edit(&store, TWO_JOBS_KEEP_ME_DISABLED);

        // Real-clock stamp so the retirement sweep does not archive it.
        store
            .retire_once("retire-me", Utc::now().with_timezone(&taipei_offset()).to_rfc3339())
            .unwrap();

        let reloaded = reload_from_disk(&store);
        let keep = reloaded.jobs.iter().find(|j| j.name == "keep-me").unwrap();
        assert!(
            !keep.enabled,
            "operator's hand-disable must survive a once_at retirement"
        );
        let retired = reloaded.jobs.iter().find(|j| j.name == "retire-me").unwrap();
        assert!(!retired.enabled);
        assert!(retired.fired_at.is_some());
    }

    #[test]
    fn external_edit_survives_remove_job() {
        let mut store = load_one_job(TWO_JOBS_YAML);
        hand_edit(&store, TWO_JOBS_KEEP_ME_DISABLED);

        assert!(store.remove_job("retire-me").unwrap());

        let reloaded = reload_from_disk(&store);
        let keep = reloaded.jobs.iter().find(|j| j.name == "keep-me").unwrap();
        assert!(
            !keep.enabled,
            "operator's hand-disable must survive a /joblist cancel"
        );
        assert!(!reloaded.jobs.iter().any(|j| j.name == "retire-me"));
    }

    #[test]
    fn corrupt_external_edit_blocks_mutation_instead_of_overwriting() {
        // If the hand-edit broke the yaml, refuse the mutation — never
        // clobber the operator's file with our stale in-memory copy.
        let mut store = load_one_job(TWO_JOBS_YAML);
        let broken = "version: 1\njobs: [this is not valid";
        hand_edit(&store, broken);

        let at = iso("2026-09-01T02:00:00Z");
        assert!(store.add_self_scheduled("財務", &wake(at, "追蹤")).is_err());

        let on_disk = std::fs::read_to_string(store.root.join("schedule.yaml")).unwrap();
        assert_eq!(on_disk, broken, "broken hand-edit must be left for the operator, not overwritten");
    }


    const DONE_YAML: &str = "version: 1\njobs:\n  - name: old-done\n    schedule: !once_at \"2026-08-01T10:00\"\n    agent: 財務\n    prompt: 補查\n    enabled: false\n    fired_at: \"2026-08-01T10:00:05+08:00\"\n  - name: recent-done\n    schedule: !once_at \"2026-10-20T10:00\"\n    agent: 財務\n    prompt: 補查\n    enabled: false\n    fired_at: \"2026-10-20T10:00:05+08:00\"\n  - name: live\n    schedule: !daily_at \"09:00\"\n    agent: 財務\n    prompt: p\n  - name: pending-once\n    schedule: !once_at \"2030-01-01T09:00\"\n    agent: 財務\n    prompt: p\n";

    fn write_schedule(dir: &Path, yaml: &str) {
        std::fs::create_dir_all(dir.join("cron")).unwrap();
        std::fs::write(dir.join("cron/schedule.yaml"), yaml).unwrap();
    }

    fn archived_names(root: &Path, month: &str) -> Vec<String> {
        let raw = std::fs::read_to_string(root.join(format!("archive/done-{month}.yaml"))).unwrap();
        let file: ScheduleFile = serde_yaml::from_str(&raw).unwrap();
        file.jobs.into_iter().map(|j| j.name).collect()
    }

    #[test]
    fn archive_moves_stale_fired_one_offs_and_keeps_recent_and_live() {
        let dir = tempdir().unwrap();
        write_schedule(dir.path(), DONE_YAML);
        // Load with a frozen clock so the startup sweep (tested separately)
        // cannot pre-empt what this test is about.
        let mut store = CronStore::load_at(dir.path(), iso("2026-08-02T00:00:00Z")).unwrap();
        store.state.last_run.insert("old-done".into(), iso("2026-08-01T02:00:05Z"));
        assert_eq!(store.jobs.len(), 4);

        let now = iso("2026-10-23T04:00:00Z");
        let out = store.archive_fired_once(now, DONE_RETENTION).unwrap();
        assert_eq!(out.archived, 1, "only the one-off fired more than 7 days ago moves");

        let names: Vec<&str> = store.jobs.iter().map(|j| j.name.as_str()).collect();
        assert_eq!(names, ["recent-done", "live", "pending-once"], "recent fired, live and pending jobs stay, in order");
        assert_eq!(archived_names(&store.root, "2026-08"), ["old-done"], "archived under the Taipei month it fired in");
        assert!(!store.state.last_run.contains_key("old-done"), "run history of an archived job is pruned");

        // The archive is the record now: schedule.yaml on disk must agree
        // with memory after the caller saves.
        store.save_jobs().unwrap();
        let on_disk = std::fs::read_to_string(store.root.join("schedule.yaml")).unwrap();
        assert!(!on_disk.contains("old-done"));
        assert!(on_disk.contains("recent-done"));
    }

    #[test]
    fn archive_appends_to_the_month_file_without_duplicating_names() {
        let dir = tempdir().unwrap();
        write_schedule(dir.path(), DONE_YAML);
        let mut store = CronStore::load_at(dir.path(), iso("2026-08-02T00:00:00Z")).unwrap();
        let now = iso("2026-10-23T04:00:00Z");
        assert_eq!(store.archive_fired_once(now, DONE_RETENTION).unwrap().archived, 1);

        // Simulate a crash between archive write and schedule save: the same
        // job is still in schedule.yaml and gets swept again.
        store.jobs.push(CronJob {
            id: None,
            name: "old-done".into(),
            schedule: Schedule::OnceAt("2026-08-01T10:00".into()),
            agent: "財務".into(),
            prompt: "補查".into(),
            notify_only: false,
            message: None,
            weekdays: vec![],
            enabled: false,
            created_by: None,
            description: None,
            dispatcher: None,
            model: None,
            effort: None,
            tier: None,
            limit_minutes: None,
            render_model: None,
            maintenance: None,
            pipeline: None,
            worklist: None,
            fired_at: Some("2026-08-01T10:00:05+08:00".into()),
            render_html: false,
            linked: None,
            ack: None,
            picks: Vec::new(),
            requested_by: None,
            wait: Vec::new(),
        });
        store.jobs.push(CronJob {
            id: None,
            name: "another-old".into(),
            schedule: Schedule::OnceAt("2026-08-03T10:00".into()),
            agent: "財務".into(),
            prompt: "補查".into(),
            notify_only: false,
            message: None,
            weekdays: vec![],
            enabled: false,
            created_by: None,
            description: None,
            dispatcher: None,
            model: None,
            effort: None,
            tier: None,
            limit_minutes: None,
            render_model: None,
            maintenance: None,
            pipeline: None,
            worklist: None,
            fired_at: Some("2026-08-03T10:00:05+08:00".into()),
            render_html: false,
            linked: None,
            ack: None,
            picks: Vec::new(),
            requested_by: None,
            wait: Vec::new(),
        });
        assert_eq!(store.archive_fired_once(now, DONE_RETENTION).unwrap().archived, 2);
        assert_eq!(
            archived_names(&store.root, "2026-08"),
            ["old-done", "another-old"],
            "second sweep appends the new name and does not duplicate the old one"
        );
    }

    #[test]
    fn retire_once_sweeps_stale_fired_jobs_into_the_archive() {
        // Call-site: retiring a one-off is the moment the list grows, so it is
        // also the moment stale records leave. Without this hook the archive
        // function exists but nothing ever calls it between restarts.
        let dir = tempdir().unwrap();
        write_schedule(dir.path(), DONE_YAML);
        let mut store = CronStore::load_at(dir.path(), iso("2026-08-02T00:00:00Z")).unwrap();
        assert!(store.jobs.iter().any(|j| j.name == "old-done"));

        store.retire_once("pending-once", Utc::now().to_rfc3339()).unwrap();

        assert!(!store.jobs.iter().any(|j| j.name == "old-done"), "stale record swept on retire");
        assert!(store.jobs.iter().any(|j| j.name == "pending-once" && j.fired_at.is_some()), "the job just retired is recent and stays");
        assert_eq!(archived_names(&store.root, "2026-08"), ["old-done"]);
        let on_disk = std::fs::read_to_string(store.root.join("schedule.yaml")).unwrap();
        assert!(!on_disk.contains("old-done"), "schedule.yaml persisted without the archived job");
    }

    #[test]
    fn load_sweeps_stale_fired_jobs_on_startup() {
        let dir = tempdir().unwrap();
        write_schedule(dir.path(), DONE_YAML);
        let store = CronStore::load_at(dir.path(), iso("2026-10-23T04:00:00Z")).unwrap();
        let names: Vec<&str> = store.jobs.iter().map(|j| j.name.as_str()).collect();
        assert_eq!(names, ["recent-done", "live", "pending-once"]);
        assert_eq!(archived_names(&store.root, "2026-08"), ["old-done"]);
        let on_disk = std::fs::read_to_string(store.root.join("schedule.yaml")).unwrap();
        assert!(!on_disk.contains("old-done"));
        // `load` is `load_at(now)` — the production entry point must sweep too.
        let src = include_str!("mod.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let needle = format!("Self::load_at(data_dir, Utc::{}())", "now");
        assert!(body.contains(&needle), "CronStore::load must delegate to load_at with the real clock");
    }

    #[test]
    fn unparseable_fired_at_is_never_archived() {
        // A stamp we cannot date is a record we cannot judge — leave it alone
        // rather than guess.
        let dir = tempdir().unwrap();
        write_schedule(
            dir.path(),
            "version: 1\njobs:\n  - name: odd\n    schedule: !once_at \"2026-08-01T10:00\"\n    agent: 財務\n    prompt: 補查\n    enabled: false\n    fired_at: \"yesterday-ish\"\n",
        );
        let mut store = CronStore::load_at(dir.path(), iso("2026-10-23T04:00:00Z")).unwrap();
        assert_eq!(store.archive_fired_once(iso("2026-10-23T04:00:00Z"), DONE_RETENTION).unwrap().archived, 0);
        assert_eq!(store.jobs.len(), 1);
        assert!(!store.root.join("archive").exists(), "nothing to archive → no archive dir created");
    }


    const IDS_YAML: &str = "version: 1\njobs:\n- id: 1\n  name: live\n  schedule: !daily_at '09:00'\n  agent: 財務\n  prompt: p\n- id: 2\n  name: done-a\n  schedule: !once_at '2026-08-01T10:00'\n  agent: 財務\n  prompt: p\n  enabled: false\n  fired_at: '2026-08-01T10:00:05+08:00'\n  created_by: self-scheduled\n- id: 3\n  name: done-b\n  schedule: !once_at '2026-08-02T10:00'\n  agent: 財務\n  prompt: p\n  enabled: false\n  fired_at: '2026-08-02T10:00:05+08:00'\n  created_by: self-scheduled\n";

    #[test]
    fn job_ids_keep_counting_up_after_archive() {
        let dir = tempdir().unwrap();
        write_schedule(dir.path(), IDS_YAML);
        let mut store = CronStore::load_at(dir.path(), iso("2026-08-02T00:00:00Z")).unwrap();
        assert_eq!(store.archive_fired_once(iso("2026-10-23T04:00:00Z"), DONE_RETENTION).unwrap().archived, 2);
        store.save_jobs().unwrap();
        assert_eq!(store.jobs.iter().filter_map(|j| j.id).max(), Some(1), "only the live job is left");

        let at = iso("2026-10-24T02:00:00Z");
        assert!(store.add_self_scheduled("財務", &wake(at, "x")).unwrap());
        let booked = store.jobs.iter().find(|j| j.name.starts_with("self-")).unwrap();
        assert_eq!(booked.id, Some(4), "continues above the archived #3, never back to #2");

        // The watermark survives a restart: it lives in state.json.
        let mut reloaded = CronStore::load(dir.path()).unwrap();
        assert_eq!(reloaded.state.max_job_id, 4);
        assert!(reloaded.add_self_scheduled("財務", &wake(at + chrono::Duration::minutes(1), "y")).unwrap());
        assert_eq!(reloaded.jobs.iter().filter_map(|j| j.id).max(), Some(5));
    }

    #[test]
    fn hand_added_jobs_without_ids_are_numbered_above_the_archive() {
        let dir = tempdir().unwrap();
        write_schedule(dir.path(), IDS_YAML);
        let mut store = CronStore::load_at(dir.path(), iso("2026-08-02T00:00:00Z")).unwrap();
        assert_eq!(store.archive_fired_once(iso("2026-10-23T04:00:00Z"), DONE_RETENTION).unwrap().archived, 2);
        store.save_jobs().unwrap();
        // Operator appends a job by hand (no id) and presses 🔄 重新載入.
        let on_disk = std::fs::read_to_string(store.root.join("schedule.yaml")).unwrap();
        std::fs::write(
            store.root.join("schedule.yaml"),
            format!("{on_disk}- name: by-hand\n  schedule: !daily_at '10:00'\n  agent: 財務\n  prompt: p\n"),
        )
        .unwrap();
        store.reload_jobs().unwrap();
        assert_eq!(
            store.jobs.iter().find(|j| j.name == "by-hand").unwrap().id,
            Some(4),
            "hand-added jobs are numbered above the archived ids too"
        );
    }


    const PAUSED_YAML: &str = "version: 1\njobs:\n- id: 1\n  name: expired-booking\n  schedule: !once_at '2026-09-22T23:30'\n  agent: 故事編輯室\n  prompt: p\n  enabled: false\n  created_by: self-scheduled\n- id: 2\n  name: future-paused\n  schedule: !once_at '2030-01-01T09:00'\n  agent: 財務\n  prompt: p\n  enabled: false\n- id: 3\n  name: paused-daily\n  schedule: !daily_at '12:00'\n  agent: 財務\n  prompt: p\n  enabled: false\n- id: 4\n  name: live-once-catchup\n  schedule: !once_at '2026-10-01T09:00'\n  agent: 財務\n  prompt: p\n";

    #[test]
    fn a_disabled_one_off_whose_time_passed_is_archived_as_expired() {
        let dir = tempdir().unwrap();
        write_schedule(dir.path(), PAUSED_YAML);
        let mut store = CronStore::load_at(dir.path(), iso("2026-09-23T00:00:00Z")).unwrap();
        let out = store.archive_fired_once(iso("2026-10-23T04:00:00Z"), DONE_RETENTION).unwrap();
        assert_eq!(out.archived, 1);
        let names: Vec<&str> = store.jobs.iter().map(|j| j.name.as_str()).collect();
        assert_eq!(names, ["future-paused", "paused-daily", "live-once-catchup"]);
        assert_eq!(archived_names(&store.root, "2026-09"), ["expired-booking"], "filed under the month its time passed");
    }

    #[test]
    fn set_enabled_flips_the_job_by_id_and_persists() {
        let mut store = load_one_job(TWO_JOBS_YAML);
        assert_eq!(store.set_enabled(1, false).unwrap().as_deref(), Some("keep-me"));
        let reloaded = reload_from_disk(&store);
        assert!(!reloaded.jobs.iter().find(|j| j.name == "keep-me").unwrap().enabled, "pause must be persisted");
        assert_eq!(store.set_enabled(1, true).unwrap().as_deref(), Some("keep-me"));
        let reloaded = reload_from_disk(&store);
        assert!(reloaded.jobs.iter().find(|j| j.name == "keep-me").unwrap().enabled, "▶ 啟用 must be persisted");
        assert_eq!(store.set_enabled(99, true).unwrap(), None, "unknown id is reported, not invented");
    }
}
