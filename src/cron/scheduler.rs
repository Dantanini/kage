//! Tokio scheduler that drives [`super::CronStore`] jobs.
//!
//! Loop: scan all enabled jobs → pick earliest `next_due` → sleep until
//! that instant (or 60s, whichever sooner) → fire the job → record
//! `last_run` → persist `state.json` → repeat.
//!
//! Firing bypasses the router (we already know which agent owns the
//! prompt) but goes through the reviewer when one is configured, so
//! scheduled replies get the same safety pass as user-initiated ones.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use teloxide::types::ChatId;
use tokio::sync::Mutex;
use tokio::time;
use tracing::{error, info, warn};

use crate::agents::LoadedAgent;
use crate::audit::writer::{AuditEvent, AuditSink};
use crate::audit::EventType;
use crate::bot::dispatcher::AgentDispatcher;
use crate::bot::effort::EffortLevel;

use super::pauses::PauseStore;
use super::runs::{self, RunRecord, RunStatus, RunTrigger};
use super::{taipei_offset, CronJob, CronStore, Schedule};

/// Role a scheduled LLM turn is dispatched as. Unchanged from before
/// `requested_by` existed; who the turn is *for* (and so what it may fetch
/// from other agents) is `cron::acting_role`.
const CRON_DISPATCH_ROLE: &str = "owner";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RunNowResult {
    Accepted,
    Queued,
    Running,
    Unavailable,
    Restarting,
}

/// `Posted` and `Failed` carry the text that was handed to Telegram, without
/// the `[cron · …]` header.
enum Delivery {
    Quiet,
    Posted(String),
    Failed(String),
}

impl Delivery {
    fn status(&self) -> RunStatus {
        match self {
            Self::Quiet | Self::Posted(_) => RunStatus::Succeeded,
            Self::Failed(_) => RunStatus::Failed,
        }
    }

    fn is_quiet(&self) -> bool {
        matches!(self, Self::Quiet)
    }

    /// What the HTML report is made from, so that it says what the message
    /// says: rewritten or not, with kage's own lines under it.
    fn text(&self) -> &str {
        match self {
            Self::Quiet => "",
            Self::Posted(text) | Self::Failed(text) => text,
        }
    }
}

/// What [`CronScheduler::handle_agent_markers`] made of a reply.
struct HandledReply {
    /// The agent's words, without the markers.
    text: String,
    /// What kage has to say about bookings it refused; empty = nothing.
    notice: String,
    attachments: Vec<std::path::PathBuf>,
    stray_removed: usize,
}

/// Async builder injected by main.rs: `(kind, model)` → a ready dispatcher.
/// Boxed-future form so the scheduler stays free of main.rs's env plumbing
/// (roles / sibling agents / supervisor name are captured in the closure).
///
/// The model arg is `Option<String>`: `Some(id)` pins the model, `None` omits
/// the override so the vendor's own default decides. `None` is how the
/// `latest` sentinel reaches codex (its default is what OpenAI keeps current —
/// see [`crate::bot::model_catalog::resolve_model_field`]).
pub type DispatcherFactory = Arc<
    dyn Fn(
            crate::config::DispatcherKind,
            Option<String>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Arc<dyn AgentDispatcher>, String>> + Send>,
        > + Send
        + Sync,
>;

/// `build`, with `gate` installed in every dispatcher it makes. The router is
/// handed the gate at boot and passes it on; a job's own dispatcher (a tier, a
/// pinned model) is built later, by this factory, and would never hear of it.
pub fn with_gate(build: DispatcherFactory, gate: Arc<dyn crate::bot::approval::ApprovalGate>) -> DispatcherFactory {
    Arc::new(move |kind, model| {
        let (building, gate) = (build(kind, model), gate.clone());
        Box::pin(async move {
            let dispatcher = building.await?;
            dispatcher.set_approval_gate(gate).await;
            Ok(dispatcher)
        })
    })
}

pub type AgentKindResolver = Arc<
    dyn Fn(
            String,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<crate::config::DispatcherKind>> + Send>,
        > + Send
        + Sync,
>;

/// Cache of factory-built dispatchers keyed by `(kind, raw_model)` — the raw
/// (pre-`latest`-resolution) model string, so `model: latest` and a concrete
/// id cache under distinct keys.
pub type OverrideCache =
    Mutex<HashMap<(crate::config::DispatcherKind, String), Arc<dyn AgentDispatcher>>>;

/// Maximum sleep between loop iterations. Even when the next job isn't
/// due for hours we wake up periodically to catch schedule.yaml hot-
/// reloads (Phase B — not yet implemented) and to surface a heartbeat
/// in the log.
const HEARTBEAT_MAX_SLEEP: Duration = Duration::from_secs(60);

pub struct ProactiveSchedule {
    runtime: Arc<crate::proactive::Runtime>,
    data_dir: std::path::PathBuf,
    owner_dm: Option<i64>,
}

impl ProactiveSchedule {
    pub fn new(
        runtime: Arc<crate::proactive::Runtime>,
        data_dir: std::path::PathBuf,
        owner_dm: Option<i64>,
    ) -> Self {
        Self { runtime, data_dir, owner_dm }
    }
}

/// Driver that owns a [`CronStore`] behind a Mutex and a dispatcher
/// reference. Constructed in main.rs after [`super::CronStore::load`].
pub struct CronScheduler {
    /// Shared store — mutated on every successful fire to persist
    /// `last_run`. Behind a Mutex because the scheduler future and the
    /// admin CLI (future R28+) both need to mutate.
    pub store: Arc<Mutex<CronStore>>,
    /// Active dispatcher — same instance the daemon uses (typically a
    /// [`crate::bot::DispatcherRouter`] so each cron job dispatches via
    /// its own agent's configured model). Cron always goes through the
    /// router because per-agent model + effort decisions must apply to
    /// scheduled traffic the same as user-initiated.
    pub dispatcher: Arc<dyn AgentDispatcher>,
    /// Audit sink — every fire writes a `dispatch` event tagged with
    /// `kind = cron`.
    pub audit: Arc<dyn AuditSink>,
    /// All loaded agents, used to look up a [`LoadedAgent`] by name
    /// when a job fires. Cron jobs name their target with
    /// [`CronJob::agent`]; misses are logged + skipped (never panic
    /// the loop on a stale schedule.yaml entry).
    pub agents: Vec<LoadedAgent>,
    /// Telegram bot handle — used to push the fire's reply into the
    /// agent's forum thread.
    pub bot: crate::bot::outbound::Tg,
    /// Owner chat ID. Cron replies always land in the owner's chat
    /// (forum supergroup); per-agent thread_id picks the thread.
    pub owner_chat_id: i64,
    /// Effort tier for scheduled jobs. Defaults to L3. Higher would
    /// burn subscription cycles on routine briefs.
    pub effort: EffortLevel,
    pub dispatcher_factory: Option<DispatcherFactory>,
    /// Cache of factory-built dispatchers keyed by `(kind, model)` so N jobs
    /// sharing a combination reuse ONE instance (a codex-app-server instance
    /// spawns a child process — never build per job or per fire).
    pub override_cache: OverrideCache,
    /// Forum thread that receives the nightly maintenance summary. Source:
    /// the `routing.supervisor_agent`'s [`LoadedAgent::thread_id`] (resolved in
    /// main.rs). `None` / non-positive posts to the group's General topic.
    pub supervisor_thread_id: Option<i64>,
    /// The instance's main agent (`RoutingConfig::main_agent`). Used where a
    /// job needs a default agent, e.g. the nightly memory mirror target.
    pub main_agent: Option<String>,
    /// Tells `tier:` jobs which vendor the agent is on now (see
    /// [`AgentKindResolver`]). `None` (tests / minimal setups) = tiers are
    /// ignored with a warning.
    pub agent_kind: Option<AgentKindResolver>,
    /// What 輕／中／重 mean here (`schedule_tiers:` in config.yaml). Default =
    /// the built-in table.
    pub tiers: crate::bot::job_tier::TierSettings,
    /// Active worklist drivers, keyed by job name with their stable ids.
    running_worklists: std::sync::Mutex<HashMap<String, Option<u32>>>,
    pub lanes: super::lanes::FireLanes,
    /// People's turns in progress (the bot's [`crate::bot::in_flight`]
    /// registry), read by `wait=idle:<agent>`. `None` (tests / minimal
    /// setups) = only scheduled turns on [`Self::lanes`] count as busy.
    pub turns: Option<crate::bot::in_flight::InFlightRegistry>,
    /// Where the capacity gate reads machine load (`/proc` in production,
    /// a fake directory in tests). `None` = no capacity gate.
    pub capacity_proc: Option<std::path::PathBuf>,
    /// 重啟／重新建置的閘門（K6）。門關著時只發純提醒（say=），會開回合的排程
    /// 先不觸發：它們的到期時間不會因此前進，重啟後照原本的補跑規則跑一次。
    pub restart_gate: Option<crate::bot::restart_gate::RestartGate>,
    proactive: Option<ProactiveSchedule>,
    /// Has a scheduled reply in another language rewritten before it is
    /// posted. `None` = replies go out as written.
    reply_language: Option<super::reply_language::ReplyLanguageCheck>,
}

impl CronScheduler {
    /// Convenience constructor — picks L3 effort and wraps the store
    /// in the Arc<Mutex<...>> shape the scheduler needs.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: CronStore,
        dispatcher: Arc<dyn AgentDispatcher>,
        audit: Arc<dyn AuditSink>,
        agents: Vec<LoadedAgent>,
        bot: crate::bot::outbound::Tg,
        owner_chat_id: i64,
    ) -> Self {
        Self::from_store_arc(
            Arc::new(Mutex::new(store)),
            dispatcher,
            audit,
            agents,
            bot,
            owner_chat_id,
        )
    }

    /// Alternative constructor that accepts a pre-built `Arc<Mutex<CronStore>>`.
    /// Use this when the store Arc needs to be shared with `BotServices`
    /// so `/job` and `/joblist` can update and read it without a restart.
    pub fn from_store_arc(
        store: Arc<Mutex<CronStore>>,
        dispatcher: Arc<dyn AgentDispatcher>,
        audit: Arc<dyn AuditSink>,
        agents: Vec<LoadedAgent>,
        bot: crate::bot::outbound::Tg,
        owner_chat_id: i64,
    ) -> Self {
        Self {
            store,
            dispatcher,
            audit,
            agents,
            bot,
            owner_chat_id,
            effort: EffortLevel::default(),
            dispatcher_factory: None,
            override_cache: Mutex::new(HashMap::new()),
            supervisor_thread_id: None,
            main_agent: None,
            agent_kind: None,
            tiers: Default::default(),
            running_worklists: Default::default(),
            lanes: super::lanes::FireLanes::default(),
            turns: None,
            capacity_proc: None,
            restart_gate: None,
            proactive: None,
            reply_language: None,
        }
    }

    /// Which vendor will run this job's turn, for the prompt: the tier's pick,
    /// else the job's own override, else the agent's current vendor. `None`
    /// when it cannot be told (no resolver) — the prompt then promises nothing.
    /// Also `None` for a `render_html` job: its HTML report is built from the
    /// final reply only, so the whole report has to stay in that reply.
    async fn midway_kind(
        &self,
        job: &CronJob,
        tier_kind: Option<crate::config::DispatcherKind>,
        agent: &LoadedAgent,
    ) -> Option<crate::config::DispatcherKind> {
        if job.render_html {
            return None;
        }
        use crate::bot::job_tier::OwnModel;
        let own_kind = match job.own_model() {
            OwnModel::Pinned(kind, _) => Some(kind),
            OwnModel::Same | OwnModel::Unset => None,
        };
        if let Some(k) = tier_kind.or(own_kind) {
            return Some(k);
        }
        match &self.agent_kind {
            Some(resolve) => resolve(agent.handle.name.clone()).await,
            None => None,
        }
    }

    /// What this job's `tier:` changes right now — `(model override, effort
    /// override)`, see [`super::tier_override`]. Untiered jobs never ask the
    /// resolver. A tier that cannot be resolved is logged, never fatal.
    pub async fn tier_choice(
        &self,
        job: &CronJob,
    ) -> (Option<(crate::config::DispatcherKind, String)>, Option<EffortLevel>) {
        let Some(tier) = job.tier else {
            return (None, None);
        };
        let kind = match &self.agent_kind {
            Some(resolve) => resolve(job.agent.clone()).await,
            None => None,
        };
        if kind.is_none() {
            warn!(
                target: "kage::cron",
                job = job.name,
                agent = job.agent,
                tier = tier.label(),
                "job has a tier but the agent's dispatcher kind is unknown — running as if untiered"
            );
        }
        let choice = super::tier_override(job, kind, &self.tiers);
        info!(
            target: "kage::cron",
            job = job.name,
            tier = tier.label(),
            ?kind,
            model = ?choice.0.as_ref().map(|(_, m)| m.as_str()),
            effort = ?choice.1.map(|e| e.as_u8()),
            "tier resolved"
        );
        choice
    }

    /// Attach the agent → dispatcher-kind lookup that `tier:` jobs need.
    pub fn with_agent_kind_resolver(mut self, resolver: AgentKindResolver) -> Self {
        self.agent_kind = Some(resolver);
        self
    }

    /// Set what 輕／中／重 mean (`schedule_tiers:` in config.yaml).
    pub fn with_tier_settings(mut self, tiers: crate::bot::job_tier::TierSettings) -> Self {
        self.tiers = tiers;
        self
    }

    /// Attach the fire-time dispatcher factory for per-job `dispatcher` +
    /// `model` overrides. Builder-style so the construction site stays
    /// readable.
    pub fn with_dispatcher_factory(mut self, factory: DispatcherFactory) -> Self {
        self.dispatcher_factory = Some(factory);
        self
    }

    /// Share the restart gate with the message entry points (K6).
    pub fn with_restart_gate(mut self, gate: crate::bot::restart_gate::RestartGate) -> Self {
        self.restart_gate = Some(gate);
        self
    }

    /// Share the in-flight board with other readers (the `/joblist` view).
    pub fn with_flying_board(mut self, board: super::lanes::FlyingBoard) -> Self {
        self.lanes = super::lanes::FireLanes::sharing(board);
        self
    }

    /// Let `wait=idle:<agent>` see people's turns, not only scheduled ones.
    pub fn with_turn_registry(mut self, turns: crate::bot::in_flight::InFlightRegistry) -> Self {
        self.turns = Some(turns);
        self
    }

    /// Hold one-off model turns back while the machine is busy (see
    /// [`super::ready::Load`]); `proc_root` is `/proc` in production.
    pub fn with_capacity_gate(mut self, proc_root: impl Into<std::path::PathBuf>) -> Self {
        self.capacity_proc = Some(proc_root.into());
        self
    }

    /// Set the instance's main agent (see `RoutingConfig::main_agent`).
    pub fn with_main_agent(mut self, main_agent: impl Into<String>) -> Self {
        self.main_agent = Some(main_agent.into());
        self
    }

    /// Set the forum thread that receives the nightly maintenance summary.
    /// Builder-style; `None` posts to the group's General topic.
    pub fn with_supervisor_thread(mut self, supervisor_thread_id: Option<i64>) -> Self {
        self.supervisor_thread_id = supervisor_thread_id;
        self
    }

    pub fn with_proactive(mut self, proactive: Option<ProactiveSchedule>) -> Self {
        self.proactive = proactive;
        self
    }

    /// Check the language of scheduled replies (see [`super::reply_language`]).
    pub fn with_reply_language(mut self, check: Option<super::reply_language::ReplyLanguageCheck>) -> Self {
        self.reply_language = check;
        self
    }

    async fn sweep_proactive_if_due(self: &Arc<Self>, now: chrono::DateTime<Utc>) {
        use crate::bot::restart_gate::Work;
        use crate::proactive::SweepContext;
        let Some(schedule) = &self.proactive else { return };
        let Some(reason) = schedule.runtime.due(now) else { return };
        let Ok(in_sweep) = schedule.runtime.sweeping.clone().try_lock_owned() else { return };
        let work = self.restart_gate.as_ref().map(|gate| gate.start_work(Work::Update, now));
        if self.restart_gate.as_ref().is_some_and(|gate| gate.in_progress()) {
            return;
        }
        if let Some(turns) = &self.turns {
            if !turns.snapshot().await.is_empty() {
                return;
            }
        }

        let scheduler = self.clone();
        tokio::spawn(async move {
            let (_in_sweep, _work) = (in_sweep, work);
            let Some(schedule) = &scheduler.proactive else { return };
            crate::calendar::ensure_fresh(Utc::now()).await;
            let now = Utc::now();
            let owner_dm = schedule.owner_dm;
            let mail = if let Some(since) = schedule.runtime.mail_since(now, owner_dm) {
                crate::mail::fetch_proactive_changes(&schedule.data_dir, since, now)
                    .await.transpose()
            } else {
                None
            };
            let context = SweepContext { reason, now, owner_dm, audit: scheduler.audit.as_ref() };
            schedule.runtime.sweep(
                context,
                mail,
                |candidates| scheduler.judge_proactive(candidates),
                |delivery| scheduler.bot.reply_once(
                    delivery.target.chat_id, delivery.target.thread_id,
                    delivery.source.chat_id, delivery.source.message_id, delivery.text,
                ),
                Utc::now,
            ).await;
        });
    }

    async fn judge_proactive(&self, candidates: Vec<crate::proactive::Candidate>) -> Result<String, String> {
        // Asked through the tool-free entry, so evidence cannot grant access
        // to connectors, files, sessions or external tools.
        let kind = crate::config::DispatcherKind::Claude;
        let agent = candidates[0].agent();
        let _lane = self.lanes.enter(super::lanes::Lane::Model, agent).await;
        if let Some(root) = self.capacity_proc.as_deref() {
            let pressure = super::ready::Load::read(root, 0).over(self.lanes.cap());
            if !pressure.is_empty() {
                return Err("background model capacity unavailable".into());
            }
        }
        let binary = crate::router::factory::claude_binary();
        let ask = crate::judge::Ask {
            binary: &binary,
            agent,
            note: Some("proactive_followup"),
            claude: crate::judge::ClaudeModel::CAREFUL,
            prompt: &crate::proactive::judgment_prompt(&candidates),
            deadline: Duration::from_secs(60),
        };
        crate::judge::ask(kind, ask).await.map_err(|err| err.to_string())
    }

    /// Run forever. Designed to be spawned with `tokio::spawn`. The
    /// returned future never resolves unless the process is killed —
    /// errors during fire are logged + audited but don't abort the loop
    /// (cron robustness > exit-on-first-fail).
    pub async fn run(self: Arc<Self>) {
        info!(target: "kage::cron", "cron scheduler started");
        loop {
            let now = Utc::now();
            self.sweep_proactive_if_due(now).await;
            // ✅／⏰ reminders whose follow-up is due (see `cron::ack`). The
            // loop wakes at least every HEARTBEAT_MAX_SLEEP, so a nudge is at
            // most a minute late.
            self.nudge_reminders(now).await;
            let (due_job, sleep_for) = {
                let mut flying = self.lanes.flying();
                let mut guard = self.store.lock().await;
                if let Some(g) = self.restart_gate.as_ref().filter(|g| g.in_progress()) {
                    if let Err(e) = guard.sync_external_edits() {
                        warn!(target: "kage::cron", "schedule.yaml re-read while restarting failed — using the in-memory copy: {e}");
                    }
                    g.note_deferred(due_but_held(&guard, now, &flying));
                    flying.extend(held_while_restarting(&guard.jobs));
                }
                next_due_job_synced(&mut guard, now, &flying, &self.lanes.flying_ids())
            };
            match due_job {
                Some(job) => {
                    self.launch_due(job, RunTrigger::Scheduled).await;
                }
                None => {
                    // Either no enabled jobs, or the earliest is still
                    // in the future — sleep, then re-scan.
                    time::sleep(sleep_for).await;
                }
            }
        }
    }

    /// Resolve the current job by stable id, then use the same launch path
    /// as the scheduler loop.
    pub(crate) async fn run_now(self: &Arc<Self>, id: u32) -> RunNowResult {
        let job = {
            let mut store = self.store.lock().await;
            if let Err(error) = store.sync_external_edits() {
                warn!(target: "kage::cron", job_id = id, "schedule.yaml re-read before manual run failed: {error}");
                return RunNowResult::Unavailable;
            }
            store.jobs.iter().find(|job| job.run_now_id() == Some(id)).cloned()
        };
        let Some(job) = job else { return RunNowResult::Unavailable };
        self.launch_due(job, RunTrigger::Manual).await
    }

    /// Check readiness before sending either trigger to the shared lanes.
    /// A scheduled one-off may be deferred while its conditions are unmet.
    async fn launch_due(self: &Arc<Self>, job: CronJob, trigger: RunTrigger) -> RunNowResult {
        if !job.notify_only && self.restart_gate.as_ref().is_some_and(|gate| gate.in_progress()) {
            return RunNowResult::Restarting;
        }
        // One clock reading for the whole launch: the skip the readiness
        // check sees and the skip the fire path spends are on the same day.
        // A one-off that was picked up late (service down over its time) is
        // due at its own time, so its skip is the one on that day.
        let due = super::ready::due_time(&job.schedule, Utc::now());
        if self.hold_until_ready(&job, due).await {
            return RunNowResult::Unavailable;
        }
        self.spawn_fire(job, due, trigger)
    }

    /// `true` = not ready: some `wait=` condition fails, or (for a one-off
    /// model turn, when the capacity gate is on) the machine is too busy —
    /// the job was moved later (see [`CronStore::defer_once`]) and must not
    /// fire now. A hold that lasts [`super::ready::WAIT_NOTICE_AFTER`] is
    /// announced once in the job's topic. Kinds that cannot be moved
    /// (anything but a one-off) are never held.
    async fn hold_until_ready(self: &Arc<Self>, job: &CronJob, due: chrono::DateTime<Utc>) -> bool {
        if !super::ready::deferrable(&job.schedule) {
            if !job.wait.is_empty() {
                warn!(
                    target: "kage::cron",
                    job = job.name,
                    "wait= only applies to one-off jobs — firing as usual"
                );
            }
            return false;
        }
        let mut facts = super::ready::Facts { busy_agents: self.lanes.busy_agents(), ..Default::default() };
        if let Some(turns) = &self.turns {
            facts.busy_agents.extend(turns.snapshot().await.into_iter().map(|t| t.agent));
        }
        let flying = self.lanes.flying();
        let mut guard = self.store.lock().await;
        // The copy in hand was picked before the awaits above; a cancel,
        // disable or hand re-time that landed meanwhile must win — so read
        // schedule.yaml again and compare against the live entry. A file that
        // cannot be read is no reason to hold back: the in-memory copy decides.
        if let Err(e) = guard.sync_external_edits() {
            warn!(target: "kage::cron", job = job.name, "schedule.yaml re-read before release failed — using the in-memory copy: {e}");
        }
        let same_time = |live: &super::Schedule| match (live, &job.schedule) {
            (super::Schedule::OnceAt(a), super::Schedule::OnceAt(b)) => match (super::parse_once_at(a), super::parse_once_at(b)) {
                (Ok(x), Ok(y)) => x == y,
                _ => a == b,
            },
            _ => false,
        };
        let Some(live) = guard
            .jobs
            .iter()
            .find(|j| j.name == job.name && j.enabled && j.fired_at.is_none() && same_time(&j.schedule))
            .cloned()
        else {
            info!(target: "kage::cron", job = job.name, "cancelled, disabled or re-timed while being checked — not firing");
            return true;
        };
        // From here on the re-read entry decides, not the copy picked earlier:
        // a `wait=` added or taken off by hand meanwhile counts.
        let wait = live.wait;
        let gated = self.capacity_proc.is_some() && Self::lane_for(job) == super::lanes::Lane::Model;
        if wait.is_empty() && !gated {
            return false;
        }
        // Work lists run for hours in the background after their one-off
        // was stamped fired and left the flight board: their agent is busy.
        if let Ok(running) = self.running_worklists.lock() {
            facts.busy_agents.extend(guard.jobs.iter().filter(|j| worklist_running(&running, j)).map(|j| j.agent.clone()));
        }
        // A skip is keyed on the Taipei day; moving the job could carry it
        // past midnight and out of its skip. Let the fire path spend the skip
        // now (it posts the skip notice, no model turn).
        if let Some(id) = job.id {
            let today = due.with_timezone(&super::taipei_offset()).date_naive();
            let skipped = super::pauses::PauseStore::load(&guard.root)
                .map(|p| p.file.pauses.iter().any(|e| e.job_id == id && e.date == today))
                .unwrap_or(false);
            if skipped {
                return false;
            }
        }
        if wait.iter().any(|c| matches!(c, super::ready::WaitCond::Job(_))) {
            facts.finished_jobs = super::ready::finished_jobs(&guard);
        }
        let mut waiting_for: Vec<String> =
            super::ready::unmet(&wait, &facts).iter().map(|c| c.plain()).collect();
        if gated {
            let model_turns = guard
                .jobs
                .iter()
                .filter(|j| flying.contains(&j.name) && Self::lane_for(j) != super::lanes::Lane::Free)
                .count() as u32;
            let root = self.capacity_proc.as_deref().expect("gated implies a proc root");
            waiting_for.extend(super::ready::Load::read(root, model_turns).over(self.lanes.cap()));
        }
        if waiting_for.is_empty() {
            if let Err(e) = guard.clear_waiting(&job.name) {
                warn!(target: "kage::cron", job = job.name, "could not clear the waiting record: {e:#}");
            }
            return false;
        }
        let waiting_for = waiting_for.join("、");
        let now = Utc::now();
        let until = now + super::ready::RECHECK_AFTER;
        let seen_at = match &job.schedule {
            super::Schedule::OnceAt(at) => at.as_str(),
            _ => "",
        };
        match guard.defer_once(&job.name, seen_at, until) {
            Ok(true) => info!(
                target: "kage::cron",
                job = job.name,
                agent = job.agent,
                waiting_for,
                "not ready — moved 5 minutes later, no model turn"
            ),
            Ok(false) => warn!(
                target: "kage::cron",
                job = job.name,
                waiting_for,
                "not ready, and the job was fired, removed or re-timed meanwhile — left as it is, not firing"
            ),
            Err(e) => error!(
                target: "kage::cron",
                job = job.name,
                waiting_for,
                "not ready; saving the later time failed (kept in memory): {e:#}"
            ),
        }
        let notice_since = match guard.note_waiting(&job.name, now, &waiting_for) {
            Ok(since) => since,
            Err(e) => {
                warn!(target: "kage::cron", job = job.name, "could not save the waiting record: {e:#}");
                None
            }
        };
        drop(guard);
        if let Some(since) = notice_since {
            let text = long_wait_notice(job, since, &waiting_for);
            // A slow Telegram must not hold up the scheduler loop.
            // Marked sent only once it went out: a failed or interrupted send
            // is tried again at the next check.
            let (me, agent, name) = (self.clone(), job.agent.clone(), job.name.clone());
            tokio::spawn(async move {
                if me.try_post_notice(&agent, &text).await {
                    if let Err(e) = me.store.lock().await.mark_noticed(&name) {
                        warn!(target: "kage::cron", job = name, "could not record the notice as sent: {e:#}");
                    }
                }
            });
        }
        true
    }

    /// 跑道：say=、工作清單啟動不排隊；夜間維護獨佔；其餘是模型回合。
    pub fn lane_for(job: &CronJob) -> super::lanes::Lane {
        use super::lanes::Lane;
        if job.maintenance.is_some() {
            Lane::Exclusive
        } else if job.worklist.is_some() || job.notify_only {
            Lane::Free
        } else {
            Lane::Model
        }
    }

    /// 登記飛行中→背景等跑道→fire。已經在飛的不再觸發（迴圈本來就會跳過，
    /// 這裡再擋一次）。
    /// `due` is when the job came due, taken before queueing for a lane: a
    /// queue that runs past midnight must still honour that day's skip.
    fn spawn_fire(self: &Arc<Self>, job: CronJob, due: chrono::DateTime<Utc>, trigger: RunTrigger) -> RunNowResult {
        use super::lanes::FlightConflict;
        let title = crate::bot::joblist_view::job_title(&job);
        let flight = match self.lanes.take_off(&job.name, job.id, &job.agent, &title) {
            Ok(flight) => flight,
            Err(FlightConflict::Queued) => return RunNowResult::Queued,
            Err(FlightConflict::Running) => return RunNowResult::Running,
        };
        if trigger == RunTrigger::Manual && job.worklist.is_some()
            && worklist_running(&self.running_worklists.lock().unwrap_or_else(|p| p.into_inner()), &job)
        {
            return RunNowResult::Running;
        }
        info!(target: "kage::cron", job = job.name, agent = job.agent, ?trigger, "firing");
        let me = self.clone();
        tokio::spawn(async move {
            let _flight = flight;
            let _pass = me.lanes.enter(Self::lane_for(&job), &job.agent).await;
            _flight.mark_started();
            me.fire(&job, due, trigger).await;
        });
        RunNowResult::Accepted
    }

    async fn fire(self: &Arc<Self>, job: &CronJob, due: chrono::DateTime<Utc>, trigger: RunTrigger) {
        use tracing::Instrument;
        let started = Utc::now();
        let trace = crate::trace::TraceId::for_cron(job.id, &job.name, started);
        let span = tracing::info_span!("turn", trace = %trace);
        crate::trace::scope(trace, self.fire_traced(job, started, due, trigger).instrument(span)).await
    }

    /// `due` is when the job came due (before any lane queue); `started` is
    /// when it actually runs. The one-time skip list is keyed on `due`'s
    /// Taipei day; `started` stamps last_run, audits and the fire record.
    async fn fire_traced(
        self: &Arc<Self>,
        job: &CronJob,
        started: chrono::DateTime<Utc>,
        due: chrono::DateTime<Utc>,
        trigger: RunTrigger,
    ) {
        // Persist last_run BEFORE dispatching so that if dispatch hangs
        // indefinitely (e.g. network drop mid-LLM-call) and kage is
        // restarted, we don't re-fire the same daily slot.
        let cron_root = {
            let mut guard = self.store.lock().await;
            if trigger == RunTrigger::Scheduled {
                guard.state.last_run.insert(job.name.clone(), started);
                if let Err(e) = guard.save_state() {
                    error!(target: "kage::cron", job = job.name, "save_state: {e:#}");
                }
            }
            guard.root.clone()
        };

        // One-time pause check — AFTER the last_run persist above, mirroring
        // the existing "record last_run first so a crash can't double-fire"
        // ordering. A hit consumes the pause (moves it to `consumed`), audits
        // the skip, notifies the job's thread, and returns without dispatching.
        // A job with no id can't be paused (nothing to key on), so we only
        // check when `id` is present.
        if let Some(id) = job.id.filter(|_| trigger == RunTrigger::Scheduled) {
            let now_tw = started.with_timezone(&taipei_offset());
            let due_day = due.with_timezone(&taipei_offset()).date_naive();
            match PauseStore::load(&cron_root) {
                Ok(mut store) => match store.check_and_consume_on(id, due_day, now_tw) {
                    Ok(Some(entry)) => {
                        // A skipped one-off is spent like a fired one: stamp it
                        // BEFORE the (slow) skip notice, or the loop picks it
                        // again (its time is still past) — also after a crash
                        // between the consumed skip and the stamp.
                        if matches!(job.schedule, Schedule::OnceAt(_)) {
                            // Not a run: whoever waits on this job must not
                            // see it as finished (recorded before the stamp).
                            if let Err(e) = self.store.lock().await.mark_skipped(id) {
                                error!(target: "kage::cron", job = job.name, "recording the skip failed: {e:#}");
                            }
                            self.retire_once_job(job, started).await;
                        }
                        self.fire_paused(job, id, &entry, started).await;
                        return;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        // Fail open: a broken pauses.yaml must not silently
                        // black-hole the job — log and dispatch as normal.
                        warn!(
                            target: "kage::cron",
                            job = job.name,
                            "pause check_and_consume failed, dispatching anyway: {e}"
                        );
                    }
                },
                Err(e) => {
                    warn!(
                        target: "kage::cron",
                        job = job.name,
                        "pauses.yaml load failed, dispatching anyway: {e}"
                    );
                }
            }
        }

        // K6／A3：被重啟延後、現在才跑的，先在它的話題說一聲是補跑。
        if trigger == RunTrigger::Scheduled && !job.notify_only {
            self.announce_catch_up(job, started).await;
        }

        let status = if job.maintenance.is_some() {
            Some(self.fire_maintenance(job).await)
        } else if job.worklist.is_some() {
            // Background: a list takes hours and must not hold up the loop.
            self.start_worklist(job, trigger).await;
            None
        } else if job.pipeline.is_some() {
            Some(self.run_turns(job, self.fire_pipeline(job, started)).await)
        } else if job.notify_only {
            Some(self.fire_notify(job, started).await)
        } else {
            Some(self.run_turns(job, self.fire_dispatch(job, started)).await)
        };

        // One-time (OnceAt) jobs auto-expire after firing: flip enabled → false
        // and stamp fired_at, then persist schedule.yaml. Kept (not deleted) as
        // a record so /joblist can show it as ⏸ 已完成. Runs after the fire
        // attempt (success or failure) — a one-time job is spent once attempted,
        // matching the "record before dispatch so a crash can't double-fire"
        // spirit of last_run above. A pause-skipped fire returned earlier; a
        // recurring job stays live for its next occurrence, a skipped one-off
        // is retired in that branch.
        if trigger == RunTrigger::Scheduled && matches!(job.schedule, Schedule::OnceAt(_)) {
            self.retire_once_job(job, started).await;
        }
        if let Some(status) = status {
            self.record_run(job, started, Utc::now(), trigger, status).await;
        }
    }

    async fn record_run(
        &self,
        job: &CronJob,
        started_at: chrono::DateTime<Utc>,
        finished_at: chrono::DateTime<Utc>,
        trigger: RunTrigger,
        status: RunStatus,
    ) {
        let Some(id) = job.id else { return };
        let store = self.store.lock().await;
        let record = RunRecord { started_at, finished_at, trigger, status };
        if let Err(error) = runs::append(&store.root, id, record) {
            warn!(target: "kage::cron", job = job.name, "could not write run history: {error}");
        }
    }

    /// Run the model turns of one fire. Each may run as long as the job says
    /// (see [`super::turn_limit`]), and one control card in the job's topic
    /// covers them all: ⏹ at any time, and when the time is up the same rules
    /// as in a conversation.
    async fn run_turns(self: &Arc<Self>, job: &CronJob, turns: impl std::future::Future<Output = RunStatus>) -> RunStatus {
        let thread = self.agents.iter().find(|a| a.handle.name == job.agent)
            .and_then(|a| (a.thread_id > 0).then_some(a.thread_id as i32));
        crate::bot::turn_control::with_limit(
            super::turn_limit(job),
            crate::bot::turn_control::run(&self.bot, self.owner_chat_id, thread, None, turns),
        )
        .await
    }

    /// 這個排程是被重啟延後、現在才跑的（見 [`crate::bot::restart_gate::RestartGate::take_catchup`]），
    /// 就在它的話題用 kage 的名義說一句。系統訊息，不進任何對話紀錄。
    async fn announce_catch_up(self: &Arc<Self>, job: &CronJob, now: chrono::DateTime<Utc>) {
        let Some(gate) = &self.restart_gate else {
            return;
        };
        let Some(c) = gate.take_catchup(&job.name, now) else {
            return;
        };
        let Some(agent) = self.agents.iter().find(|a| a.handle.name == job.agent) else {
            return;
        };
        info!(target: "kage::restart", job = job.name, "announcing a catch-up run");
        let text = crate::bot::restart_gate::catch_up_text(&c, &taipei_offset());
        self.send_to_thread(agent, &text).await;
    }

    /// Retire a fired [`Schedule::OnceAt`] job: set `enabled = false`, stamp
    /// `fired_at` (Taiwan-local RFC3339), and persist schedule.yaml atomically.
    /// The job is preserved as a record rather than removed. Best-effort: a
    /// persist failure is logged — worst case the job re-fires on the next boot,
    /// no worse than any other schedule kind after a crash mid-fire.
    async fn retire_once_job(self: &Arc<Self>, job: &CronJob, started: chrono::DateTime<Utc>) {
        let fired_at = started.with_timezone(&taipei_offset()).to_rfc3339();
        let mut guard = self.store.lock().await;
        match guard.retire_once(&job.name, fired_at) {
            Ok(()) => info!(
                target: "kage::cron",
                job = job.name,
                "once_at job fired → retired (enabled=false, fired_at stamped)"
            ),
            Err(e) => error!(
                target: "kage::cron",
                job = job.name,
                "retire once_at job save_jobs failed (may re-fire on restart): {e:#}"
            ),
        }
    }

    async fn fire_pipeline(self: &Arc<Self>, job: &CronJob, started: chrono::DateTime<Utc>) -> RunStatus {
        let Some(spec) = job.pipeline.as_ref() else {
            return RunStatus::Failed;
        };
        let Some(agent) = self.agents.iter().find(|a| a.handle.name == job.agent) else {
            warn!(
                target: "kage::cron",
                job = job.name,
                agent = job.agent,
                "pipeline fire skipped — agent not in config.yaml"
            );
            return RunStatus::Failed;
        };
        let started_tw = started.with_timezone(&taipei_offset());
        info!(
            target: "kage::cron",
            job = job.name,
            agent = job.agent,
            stages = spec.stages.len(),
            "pipeline job firing"
        );

        let run = super::pipeline::run_pipeline(
            spec,
            agent,
            &job.name,
            job.effort,
            self.effort,
            started_tw,
            &self.dispatcher,
            self.dispatcher_factory.as_ref(),
            &self.override_cache,
        )
        .await;

        // One audit row per executed stage (kind = pipeline_stage).
        for outcome in &run.outcomes {
            let _ = self.audit.append(&AuditEvent {
                ts: Utc::now(),
                event_type: EventType::Dispatch,
                agent: Some(job.agent.clone()),
                source_role: Some("cron".to_string()),
                data: serde_json::json!({
                    "kind": "pipeline_stage",
                    "job": job.name,
                    "stage": outcome.stage_num,
                    "model": outcome.model,
                    "ok": outcome.ok,
                }),
            });
        }

        if let Some(failure) = run.failure {
            error!(
                target: "kage::cron",
                job = job.name,
                stage = failure.stage_num,
                "pipeline aborted: {}",
                failure.error
            );
            let _ = self.audit.append(&AuditEvent {
                ts: started,
                event_type: EventType::Anomaly,
                agent: Some(job.agent.clone()),
                source_role: Some("cron".to_string()),
                data: serde_json::json!({
                    "kind": "pipeline_failed",
                    "job": job.name,
                    "stage": failure.stage_num,
                    "total": failure.total,
                    "error": failure.error,
                }),
            });
            self.send_to_thread(agent, &failure.report).await;
            return failure.status;
        }

        // Whole chain succeeded → deliver the last stage's output as the
        // normal cron reply, tagged with the pipeline stage count + last model.
        if let Some((body, model)) = run.final_output {
            let effort_label = self.dispatcher.effort_name(self.effort);
            let tagged = format!(
                "[cron · pipeline {stages}段 · {agent_name}#{model}/{effort_label}/{level}]\n{body}",
                stages = spec.stages.len(),
                agent_name = agent.handle.name,
                level = self.effort.as_u8(),
            );
            // Overflow context supplied: a report too long to chunk becomes an
            // HTML attachment rather than a `cron reply lost` warning.
            let tag = CronLogTag { job: &job.name, kind: "pipeline", model: Some(model.as_str()) };
            let delivery = self.send_to_thread_with_overflow(agent, &tagged, Some((job, started)), Some(tag))
                .await;
            let sent = !delivery.is_quiet();
            let _ = self.audit.append(&AuditEvent {
                ts: started,
                event_type: EventType::Dispatch,
                agent: Some(job.agent.clone()),
                source_role: Some("cron".to_string()),
                data: serde_json::json!({
                    "kind": "cron_fire",
                    "job": job.name,
                    "pipeline": true,
                    "stages": spec.stages.len(),
                    "reply_len": body.len(),
                    "quiet": !sent,
                }),
            });
            // Same file-based completion nudge as fire_dispatch: point the
            // agent's next real turn at the final stage's brief.
            if let Some(last_brief) = run.completed_briefs.last() {
                append_pending_notice(&agent.handle.repo_path, started_tw, &job.name, last_brief);
            }
            // Optional Claude-styled HTML render of the final stage output —
            // non-fatal, runs after the text version is delivered.
            if job.render_html && sent {
                self.render_and_send_html(job, agent, delivery.text(), started).await;
            }
            delivery.status()
        } else {
            RunStatus::Failed
        }
    }

    /// Start driving a work list in the background (see [`super::worklist`]).
    /// Returns at once. Skipped when the same job's list is already running,
    /// or when the agent is not in config.
    async fn start_worklist(self: &Arc<Self>, job: &CronJob, trigger: RunTrigger) -> bool {
        use super::worklist::StopReason;
        use tracing::Instrument;
        let started = Utc::now();
        let Some(spec) = job.worklist.clone() else {
            return false;
        };
        let Some(agent) = self.agents.iter().find(|a| a.handle.name == job.agent).cloned() else {
            warn!(target: "kage::cron", job = job.name, agent = job.agent, "worklist skipped — agent not in config.yaml");
            self.record_run(job, started, Utc::now(), trigger, RunStatus::Failed).await;
            return false;
        };
        let cron_root = self.store.lock().await.root.clone();
        let path = spec.file_path(&cron_root);
        let verify_dir = spec.verify_dir(&cron_root);
        if !claim_worklist(&self.running_worklists, job) {
            info!(target: "kage::cron", job = job.name, "worklist already running — this fire is skipped");
            return false;
        }
        info!(target: "kage::cron", job = job.name, file = %path.display(), "worklist starting");
        let me = self.clone();
        let job = job.clone();
        // The run gets a turn number of its own, so the report it posts is
        // filed under it and /trace on the report finds the run (夜班第二輪
        // 清單 6). Without it the spawned task has no current number and
        // `record_delivery` drops the line.
        let trace = crate::trace::TraceId::for_cron(job.id, &job.name, Utc::now());
        let span = tracing::info_span!("worklist", job = %job.name, trace = %trace);
        tokio::spawn(crate::trace::scope(
            trace,
            async move {
                let env = SchedulerWorklistEnv {
                    sched: me.clone(),
                    job: job.clone(),
                    agent: agent.clone(),
                    verify_dir,
                    limit: super::turn_limit(&job),
                    trigger,
                    handoff: std::sync::Mutex::new(None),
                };
                let sum = super::worklist::run_worklist(&job.name, &path, &spec, &env).await;
                match &sum.error {
                    Some(e) => error!(target: "kage::cron", job = job.name, "worklist: {e}"),
                    None => info!(target: "kage::cron", job = job.name, stop = ?sum.stop, reported = sum.reported, "worklist stopped"),
                }
                let _ = me.audit.append(&AuditEvent {
                    ts: Utc::now(),
                    event_type: EventType::Dispatch,
                    agent: Some(job.agent.clone()),
                    source_role: Some("cron".to_string()),
                    data: serde_json::json!({
                        "kind": "worklist_run",
                        "job": job.name,
                        "stop": sum.stop,
                        "reported": sum.reported,
                        "error": sum.error,
                    }),
                });
                let status = match sum.stop {
                    Some(StopReason::Deadline) => RunStatus::TimedOut,
                    Some(StopReason::Finished) if sum.error.is_none() && !sum.blocked_items && sum.reported => {
                        RunStatus::Succeeded
                    }
                    _ => RunStatus::Failed,
                };
                me.record_run(
                    &job,
                    sum.started_at.unwrap_or(started),
                    sum.finished_at.unwrap_or_else(Utc::now),
                    sum.trigger.unwrap_or(trigger),
                    status,
                ).await;
                if let Ok(mut set) = me.running_worklists.lock() {
                    set.remove(&job.name);
                }
            }
            .instrument(span),
        ));
        true
    }

    /// After a restart: pick up every work list that was mid-item or ended
    /// without its report going out. Disabled / spent jobs count too — a
    /// once-at list is retired the moment it fires, long before it finishes.
    pub async fn resume_worklists(self: &Arc<Self>) {
        let (jobs, root) = {
            let guard = self.store.lock().await;
            (guard.jobs.clone(), guard.root.clone())
        };
        for job in jobs.iter().filter(|j| j.worklist.is_some()) {
            let spec = job.worklist.as_ref().expect("filtered");
            match super::worklist::WorklistFile::load(&spec.file_path(&root)) {
                Ok(f) if f.needs_resume() => {
                    info!(target: "kage::cron", job = job.name, "worklist resumed after restart");
                    self.start_worklist(job, RunTrigger::Scheduled).await;
                }
                Ok(_) => {}
                Err(e) => warn!(target: "kage::cron", job = job.name, "worklist resume check: {e}"),
            }
        }
    }

    /// Nightly memory-maintenance path — log rotation + git sync + optional
    /// wake turn across the spec's target agents, then one summary to the
    /// supervisor thread. Delegates the whole run to
    /// [`crate::cron::maintenance::run_maintenance`]; a single agent's failure
    /// never aborts the batch (handled inside the executor).
    async fn fire_maintenance(self: &Arc<Self>, job: &CronJob) -> RunStatus {
        let Some(spec) = job.maintenance.as_ref() else {
            return RunStatus::Failed;
        };
        info!(
            target: "kage::cron",
            job = job.name,
            "maintenance job firing"
        );
        let cron_root = self.store.lock().await.root.clone();
        // Free space is measured on the data directory itself; the cron
        // subdirectory could sit on another mount.
        let data_dir = cron_root.parent().unwrap_or(&cron_root).to_path_buf();
        let succeeded = crate::cron::maintenance::run_maintenance(
            spec,
            &self.agents,
            self.dispatcher.as_ref(),
            &self.bot,
            self.owner_chat_id,
            self.supervisor_thread_id,
            self.audit.as_ref(),
            self.main_agent.as_deref(),
            &data_dir,
        )
        .await;
        if succeeded { RunStatus::Succeeded } else { RunStatus::Failed }
    }

    /// Handle a firing that matched the one-time pause list: audit the skip
    /// and post a short notice into the job's agent thread. The pause has
    /// already been consumed (moved to `consumed`) by the caller. No LLM,
    /// no dispatch — the whole point is to NOT run the job this time.
    async fn fire_paused(
        self: &Arc<Self>,
        job: &CronJob,
        id: u32,
        entry: &super::pauses::PauseEntry,
        started: chrono::DateTime<Utc>,
    ) {
        let reason = entry.reason.as_deref().unwrap_or("未註明");
        info!(
            target: "kage::cron",
            job = job.name,
            id,
            reason,
            "skipped by one-time pause list"
        );
        let _ = self.audit.append(&AuditEvent {
            ts: started,
            event_type: EventType::Dispatch,
            agent: Some(job.agent.clone()),
            source_role: Some("cron".to_string()),
            data: serde_json::json!({
                "kind": "cron_paused",
                "job": job.name,
                "id": id,
                "reason": reason,
            }),
        });
        let text = format!(
            "⏭ #{id} {name} 今日已依暫停清單跳過（原因：{reason}）",
            name = job.name,
        );
        // notify the job's thread. Agentless jobs (e.g. maintenance) have no
        // thread to post into — the audit line above is their record.
        if let Some(agent) = self.agents.iter().find(|a| a.handle.name == job.agent) {
            self.send_to_thread(agent, &text).await;
        }
    }

    /// Direct TG notification — no LLM, no audit, minimal cost.
    async fn fire_notify(self: &Arc<Self>, job: &CronJob, _started: chrono::DateTime<Utc>) -> RunStatus {
        let msg = match &job.message {
            Some(m) => m.as_str(),
            None => {
                warn!(
                    target: "kage::cron",
                    job = job.name,
                    "notify_only job has no message — skipping"
                );
                return RunStatus::Failed;
            }
        };
        let Some(agent) = self.agents.iter().find(|a| a.handle.name == job.agent) else {
            warn!(
                target: "kage::cron",
                job = job.name,
                agent = job.agent,
                "notify_only fire skipped — agent not in config.yaml"
            );
            return RunStatus::Failed;
        };
        info!(
            target: "kage::cron",
            job = job.name,
            agent = job.agent,
            "notify_only → direct TG send"
        );
        log_cron_turn(agent, msg, &CronLogTag { job: &job.name, kind: "say", model: None }, false, 0, None);
        if super::ack::wants_buttons(job) && fits_one_message(msg) {
            if let Some(id) = job.id {
                if let Some(message_id) = self.send_with_ack_buttons(agent, id, &job.picks, msg).await {
                    let now = Utc::now();
                    let mut guard = self.store.lock().await;
                    if let Err(e) = guard.modify_job(&job.name, |j| j.ack = Some(super::ack::on_posted(message_id, now))) {
                        warn!(target: "kage::cron::ack", job = job.name, "reminder posted but its ✅／⏰ record not saved: {e}");
                    }
                    return RunStatus::Succeeded;
                }
                // Buttons failed — the reminder itself must still arrive.
            }
        }
        self.send_to_thread_with_overflow(agent, msg, None, None).await.status()
    }

    /// Post `text` into `agent`'s topic with the buttons of job `id`: its own
    /// options (`picks`) when it has any, else ✅ 做完了／⏰ 晚點再說／🚫 不做了.
    /// Returns the message id; `None` when Telegram refused.
    async fn send_with_ack_buttons(self: &Arc<Self>, agent: &LoadedAgent, id: u32, picks: &[String], text: &str) -> Option<i32> {
        use teloxide::payloads::SendMessageSetters as _;
        let mut req = self.bot.send(ChatId(self.owner_chat_id), text.to_string());
        if agent.thread_id > 0 && agent.thread_id <= i32::MAX as i64 {
            req = req.message_thread_id(agent.thread_id as i32);
        }
        let rows: Vec<Vec<teloxide::types::InlineKeyboardButton>> = super::ack::button_rows(id, picks)
            .into_iter()
            .map(|row| row.into_iter().map(|(label, data)| teloxide::types::InlineKeyboardButton::callback(label, data)).collect())
            .collect();
        req = req.reply_markup(teloxide::types::InlineKeyboardMarkup::new(rows));
        match req.await {
            Ok(m) => Some(m.id.0),
            Err(e) => {
                warn!(target: "kage::cron::ack", id, "reminder with ✅／⏰ not posted: {e}");
                None
            }
        }
    }

    /// Post again every fired reminder whose follow-up is due (nobody pressed,
    /// or ⏰ came back). See `cron::ack` for when and how often.
    pub async fn nudge_reminders(self: &Arc<Self>, now: chrono::DateTime<Utc>) {
        let due: Vec<(u32, String, String, super::ack::ReminderAck, Vec<String>)> = {
            let guard = self.store.lock().await;
            guard
                .jobs
                .iter()
                .filter_map(|j| {
                    let ack = j.ack.as_ref().filter(|a| super::ack::due(a, now))?;
                    Some((j.id?, j.agent.clone(), j.message.clone()?, ack.clone(), j.picks.clone()))
                })
                .collect()
        };
        for (id, agent_name, message, ack, picks) in due {
            let posted = match self.agents.iter().find(|a| a.handle.name == agent_name) {
                Some(agent) => self.send_with_ack_buttons(agent, id, &picks, &super::ack::repost_text(&message, &ack, &picks)).await,
                None => {
                    warn!(target: "kage::cron::ack", id, agent = agent_name, "reminder follow-up dropped — agent not in config.yaml");
                    // Never again: an agent that is gone will not come back mid-run.
                    let mut guard = self.store.lock().await;
                    let _ = guard.modify_by_id(id, |j| {
                        if let Some(a) = j.ack.as_mut() {
                            a.nudge_at = None;
                        }
                    });
                    continue;
                }
            };
            let mut guard = self.store.lock().await;
            let saved = guard.modify_by_id(id, |j| {
                if let Some(a) = j.ack.as_mut() {
                    match posted {
                        Some(message_id) => super::ack::after_repost(a, message_id, now),
                        None => super::ack::after_failed_repost(a, now),
                    }
                }
            });
            match saved {
                Ok(_) => info!(target: "kage::cron::ack", id, posted = posted.is_some(), "reminder follow-up"),
                Err(e) => warn!(target: "kage::cron::ack", id, "reminder follow-up not saved: {e}"),
            }
        }
    }

    /// LLM-dispatch path — existing behaviour.
    async fn fire_dispatch(self: &Arc<Self>, job: &CronJob, started: chrono::DateTime<Utc>) -> RunStatus {
        // Locate the LoadedAgent by name. Stale schedule.yaml entries
        // (agent removed from config but still in schedule) get logged
        // + skipped — never panic the loop.
        let Some(agent) = self
            .agents
            .iter()
            .find(|a| a.handle.name == job.agent)
        else {
            warn!(
                target: "kage::cron",
                job = job.name,
                agent = job.agent,
                "fire skipped — agent not in config.yaml"
            );
            return RunStatus::Failed;
        };
        // Build a brief path so the agent knows where to persist its result.
        // Use Taiwan time (UTC+8) for the date/time in the path — otherwise a
        // 09:10 Taipei job lands under 01:10 (its UTC time), which confuses the
        // operator reading `memory/briefs/<date>/<time>-<job>.md`.
        let started_tw = started.with_timezone(&taipei_offset());
        let brief_date = started_tw.format("%Y-%m-%d");
        let brief_time = started_tw.format("%H%M");
        let safe_name: String = job
            .name
            .chars()
            .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '-' })
            .collect();
        let brief_path = crate::kokoro::repo_files::brief_rel(
            &brief_date.to_string(),
            &format!("{brief_time}-{safe_name}.md"),
        );
        let index_time = started_tw.format("%Y-%m-%d %H:%M");

        crate::calendar::ensure_fresh(chrono::Utc::now()).await;
        let calendar = crate::calendar::cron_block(&agent.handle.name, chrono::Utc::now());
        let self_pending = {
            let guard = self.store.lock().await;
            crate::cron::format_self_pending(&guard.jobs, &agent.handle.name, Some(&job.name))
        };

        let acting_role = super::acting_role(job, agent);
        let (tier_model, tier_effort) = self.tier_choice(job).await;
        let kind = self.midway_kind(job, tier_model.as_ref().map(|(k, _)| *k), agent).await;
        let requested_line = match &job.requested_by {
            Some(r) => format!("【這個排程是 {}（{}）要的。】\n", r.name, r.role),
            None => String::new(),
        };
        let turn_start = Utc::now();
        let limit_line = crate::bot::job_limit::prompt_line(
            crate::bot::job_limit::Timed::Turn,
            crate::bot::turn_control::limit_or(crate::bot::job_limit::DEFAULT),
            turn_start,
        );
        let prompt = format!(
            "{now}{limit_line}{rules}{requested_line}[cron 任務指示] 本次為背景排程，不在對話 thread 中執行。\
             請將執行結果（摘要、更新內容、觀察）寫入 {brief_path}。\
             寫完報告後，再往 memory/briefs/INDEX.md 追加一行索引（檔案不存在就建立），格式：\
             `- {index_time} {job_name} → {brief_path} — <一行摘要>`。{quiet}{midway}{calendar}\
             \n{self_pending}以下為任務提示：\n\n{prompt}",
            quiet = super::quiet::PROMPT_HINT,
            midway = crate::bot::midway::prompt_hint(kind),
            now = crate::bot::queue::now_line(turn_start),
            rules = crate::bot::rules_sync::card_only(&agent.handle.name),
            job_name = job.name,
            prompt = job.prompt,
        );

        // Per-job dispatcher override, resolved at FIRE time from the job's
        // CURRENT yaml fields (so config edits + reload apply on the next
        // fire — no restart, no display/behaviour drift). Build failures
        // fail-open to the router with a warning + audit.
        let dispatcher = match &tier_model {
            Some((kind, model)) => {
                resolve_dispatcher_for(
                    *kind,
                    model,
                    &self.dispatcher,
                    self.dispatcher_factory.as_ref(),
                    &self.override_cache,
                )
                .await
            }
            None => {
                resolve_job_dispatcher(
                    job,
                    &self.dispatcher,
                    self.dispatcher_factory.as_ref(),
                    &self.override_cache,
                )
                .await
            }
        };
        let dispatcher = &dispatcher;
        // Per-job effort override (valid 1..=5), else the tier's, else the
        // scheduler default.
        let effort = tier_effort.unwrap_or_else(|| super::effective_effort(job, self.effort));
        if job.effort.is_some() && job.effort.and_then(crate::bot::effort::EffortLevel::from_u8).is_none() {
            warn!(
                target: "kage::cron",
                job = job.name,
                effort = job.effort,
                "per-job effort out of range (1..=5) — using scheduler default"
            );
        }

        // Run on an ephemeral thread so cron tool calls do not accumulate in
        // the agent's conversation thread (which would trigger constant compaction).
        //
        // Pieces the model closes with a lone `[KAGE_SPLIT]` before going on
        // to a tool call are posted while the turn is still running
        // (`bot::midway`); the rest is posted below when it ends. Each piece
        // goes through the same sender as the final reply, so markers,
        // the conversation log, quiet handling and attachments are handled
        // once, there.
        let mid_label = dispatcher.model_label_for(&agent.handle.name);
        let (result, midway_sent, midway_deferred) = crate::bot::midway::run_with_midway(
            async {
                dispatcher.dispatch_ephemeral(agent, CRON_DISPATCH_ROLE, &prompt, effort).await
                    .and_then(|response| crate::bot::turn_control::check(&agent.handle.name).map(|_| response))
            },
            // A piece that asks another agent (`[KAGE_ASK]`) can only be acted
            // on at the end of the turn, by the relay below: hold it back and
            // fold it into the final reply instead of posting it with the
            // marker stripped (the question would never be asked).
            |segment: &str| !crate::bot::cross_agent::extract_ask_markers(segment).1.is_empty(),
            |segment: String| {
                let this = Arc::clone(self);
                let label = mid_label.clone();
                async move {
                    let tag = CronLogTag { job: &job.name, kind: "do", model: Some(label.as_str()) };
                    this.send_to_thread_with_overflow(agent, &segment, Some((job, started)), Some(tag)).await;
                }
            },
        )
        .await;
        // A second round (`[KAGE_ASK]`) rewrites the whole reply from the task
        // prompt; tell it what was already posted so it is not said twice.
        // The second round has no outlet, so it is not told about the mid-turn
        // send: whatever it writes must all be in its last message.
        let relay_base = relay_base_prompt(&prompt, crate::bot::midway::prompt_hint(kind));
        // It starts with the whole limit again and is told so when it does
        // (`relay_for_scheduled_turn`); the end time above is not its.
        let relay_base = relay_base_prompt(&relay_base, &limit_line);
        let relay_prompt = if midway_sent.is_empty() {
            relay_base
        } else {
            format!(
                "{relay_base}\n\n[已先送出] 這個任務的前面幾段已經在回合進行中送出，整合時不要重複送出這些內容：\n{}",
                midway_sent.join("\n---\n")
            )
        };
        let elapsed_ms = (Utc::now() - started).num_milliseconds();
        match result {
            Ok(mut response) => {
                if !midway_deferred.is_empty() {
                    response.text = format!("{}\n{}", midway_deferred.join("\n"), response.text);
                }
                let response = crate::bot::cross_agent::relay_for_scheduled_turn(
                    response,
                    agent,
                    &acting_role,
                    CRON_DISPATCH_ROLE,
                    &relay_prompt,
                    effort,
                    &self.agents,
                    dispatcher.as_ref(),
                    self.audit.as_ref(),
                )
                .await;
                let label = response
                    .actual_model
                    .clone()
                    .unwrap_or_else(|| dispatcher.model_label_for(&agent.handle.name));
                let effort_label = dispatcher.effort_name(effort);
                let tagged = format!(
                    "[cron · {agent_name}#{label}/{effort_label}/{level}]\n{body}",
                    agent_name = agent.handle.name,
                    body = response.text,
                    level = effort.as_u8()
                );
                let tag = CronLogTag { job: &job.name, kind: "do", model: Some(label.as_str()) };
                let delivery = self.send_to_thread_with_overflow(agent, &tagged, Some((job, started)), Some(tag)).await;
                let sent = !delivery.is_quiet();
                let _ = self.audit.append(&AuditEvent {
                    ts: started,
                    event_type: EventType::Dispatch,
                    agent: Some(job.agent.clone()),
                    source_role: Some("cron".to_string()),
                    data: serde_json::json!({
                        "kind": "cron_fire",
                        "job": job.name,
                        "duration_ms": elapsed_ms,
                        "reply_len": response.text.len(),
                        "quiet": !sent && midway_sent.is_empty(),
                        "midway_segments": midway_sent.len(),
                    }),
                });
                // File-based completion notice: append one line to the agent's
                // `memory/briefs/.pending-notices`. The agent picks it up on
                // its next real turn (pipeline's cron-notices hint reads then
                // clears the file). Best-effort — a dropped notice is fine
                // because the durable brief + INDEX.md are the source of truth.
                append_pending_notice(&agent.handle.repo_path, started_tw, &job.name, &brief_path);
                if job.render_html && sent {
                    self.render_and_send_html(job, agent, delivery.text(), started).await;
                }
                delivery.status()
            }
            Err(e) => {
                error!(
                    target: "kage::cron",
                    job = job.name,
                    agent = job.agent,
                    "dispatch failed: {e}"
                );
                let _ = self.audit.append(&AuditEvent {
                    ts: started,
                    event_type: EventType::Anomaly,
                    agent: Some(job.agent.clone()),
                    source_role: Some("cron".to_string()),
                    data: serde_json::json!({
                        "kind": "cron_fire_failed",
                        "job": job.name,
                        "duration_ms": elapsed_ms,
                        "error": e.to_string(),
                    }),
                });
                if let Some(notice) = cron_control_notice(&job.name, &e) {
                    self.send_to_thread(agent, &notice).await;
                } else if matches!(e, crate::bot::dispatcher::DispatchError::Timeout(_)) {
                    // Whether it really stopped depends on the dispatcher
                    // (`Vendor::timeout_stop`; app-server cannot yet) — the
                    // same resolution order the dispatch above used.
                    //
                    // Review round 2: an override whose build failed falls
                    // back to the router, so ask which one actually ran —
                    // the router means "whatever the agent is on now".
                    let ran_router = std::ptr::addr_eq(
                        Arc::as_ptr(dispatcher),
                        Arc::as_ptr(&self.dispatcher),
                    );
                    let kind = if ran_router {
                        match self.agent_kind.as_ref() {
                            Some(resolve) => resolve(agent.handle.name.clone()).await,
                            None => None,
                        }
                    } else {
                        match &tier_model {
                            Some((k, _)) => Some(*k),
                            None => job.dispatcher,
                        }
                    };
                    let stopped = kind.map(|k| {
                        matches!(
                            crate::bot::vendor::Vendor::timeout_stop(k),
                            crate::bot::vendor::TimeoutStop::KillsTree { .. } | crate::bot::vendor::TimeoutStop::NativeInterrupt { .. }
                        )
                    });
                    let brief_exists = agent.handle.repo_path.join(&brief_path).is_file();
                    let partial = crate::usage::current_trace()
                        .and_then(|t| crate::bot::partial_output::existing_partial(&t))
                        .map(|p| {
                            let tail = crate::bot::partial_output::tail_lines(&p, 5);
                            (p.display().to_string(), tail)
                        });
                    let notice = cron_timeout_notice(
                        &job.name,
                        elapsed_ms,
                        stopped,
                        brief_exists.then_some(brief_path.as_str()),
                        partial.as_ref().map(|(p, t)| (p.as_str(), t.as_str())),
                    );
                    self.send_to_thread(agent, &notice).await;
                }
                RunStatus::from(&e)
            }
        }
    }

    async fn send_to_thread(self: &Arc<Self>, agent: &LoadedAgent, text: &str) {
        self.send_to_thread_with_overflow(agent, text, None, None).await;
    }

    /// Post kage-composed text (calendar reminders, the evening digest) into
    /// `agent_name`'s topic — no model turn. A name not in config is logged
    /// and dropped, never a panic.
    pub async fn post_notice(self: &Arc<Self>, agent_name: &str, text: &str) {
        let _ = self.post_notice_checked(agent_name, text).await;
    }

    /// [`Self::post_notice`], reporting whether the text was sent — for a
    /// caller that must retry a notice that did not go out.
    pub async fn post_notice_checked(self: &Arc<Self>, agent_name: &str, text: &str) -> bool {
        let Some(agent) = self.agents.iter().find(|a| a.handle.name == agent_name) else {
            warn!(target: "kage::calendar", agent = agent_name, "notice dropped — agent not in config.yaml");
            return false;
        };
        info!(target: "kage::calendar", agent = agent_name, "posting calendar notice");
        !self.send_to_thread_with_overflow(agent, text, None, None).await.is_quiet()
    }

    /// [`Self::post_notice`] for a caller that posts its notice again itself
    /// until it is on screen: `true` only when Telegram took the text now.
    /// A send that failed is not handed to the retry queue, where a copy
    /// would arrive on top of the caller's next attempt.
    pub async fn post_notice_delivered(self: &Arc<Self>, agent_name: &str, text: &str) -> bool {
        let Some(agent) = self.agents.iter().find(|a| a.handle.name == agent_name) else {
            warn!(target: "kage::cron", agent = agent_name, "notice dropped — agent not in config.yaml");
            return false;
        };
        info!(target: "kage::cron", agent = agent_name, "posting notice");
        let delivery = crate::bot::tg_sender::without_retry_queue(
            self.send_to_thread_with_overflow(agent, text, None, None),
        )
        .await;
        matches!(delivery, Delivery::Posted(_))
    }

    /// [`Self::post_notice`], saying whether the text was handed to the sender
    /// (`false` = unknown agent, nothing posted).
    pub async fn try_post_notice(self: &Arc<Self>, agent_name: &str, text: &str) -> bool {
        let Some(agent) = self.agents.iter().find(|a| a.handle.name == agent_name) else {
            warn!(target: "kage::calendar", agent = agent_name, "notice dropped — agent not in config.yaml");
            return false;
        };
        info!(target: "kage::calendar", agent = agent_name, "posting calendar notice");
        self.send_to_thread(agent, text).await;
        true
    }

    pub async fn agent_reminders(self: &Arc<Self>) -> Vec<crate::calendar::AgentReminder> {
        let guard = self.store.lock().await;
        agent_reminders_in(&guard)
    }

    pub async fn reconcile_linked(self: &Arc<Self>) -> bool {
        use crate::calendar::LinkState;
        use crate::cron::linked;
        let now = Utc::now();
        let groups: Vec<(crate::calendar::EventLink, Vec<linked::Tied>)> = {
            let guard = self.store.lock().await;
            let mut map: std::collections::BTreeMap<String, (crate::calendar::EventLink, Vec<linked::Tied>)> =
                std::collections::BTreeMap::new();
            for j in guard.jobs.iter().filter(|j| j.enabled && j.fired_at.is_none()) {
                let (Some(link), Some(t)) = (&j.linked, linked::tied_of(j)) else { continue };
                map.entry(link.event_id.clone()).or_insert_with(|| (link.clone(), Vec::new())).1.push(t);
            }
            map.into_values().collect()
        };
        let mut waiting = false;
        for (link, tied) in groups {
            let state = crate::calendar::link_state_now(&link);
            let signature = match &state {
                LinkState::Same | LinkState::Unknown => {
                    linked::forget(&link.event_id);
                    continue;
                }
                LinkState::Moved(e) => format!("{}|{}|{}", e.start, e.end, e.all_day),
                LinkState::Gone => "gone".to_string(),
            };
            if !linked::settled(&link.event_id, &signature, now) {
                waiting = true;
                continue;
            }
            linked::forget(&link.event_id);
            match state {
                LinkState::Gone => self.linked_event_gone(&link, &tied, now).await,
                LinkState::Moved(e) => self.linked_event_moved(&link, &e, &tied, now).await,
                LinkState::Same | LinkState::Unknown => {}
            }
        }
        waiting
    }

    /// The event was deleted: its reminders are paused (not deleted), the
    /// link dropped so nothing re-triggers, and the notice offers ↩️.
    async fn linked_event_gone(
        self: &Arc<Self>,
        link: &crate::calendar::EventLink,
        tied: &[crate::cron::linked::Tied],
        now: chrono::DateTime<Utc>,
    ) {
        use crate::cron::linked;
        let tz = taipei_offset();
        let (restores, root) = {
            let mut guard = self.store.lock().await;
            let mut restores = Vec::new();
            for t in tied {
                let before = guard.jobs.iter().find(|j| j.name == t.name).map(|j| linked::Restore {
                    name: j.name.clone(),
                    schedule: j.schedule.clone(),
                    enabled: j.enabled,
                });
                match guard.modify_job(&t.name, |j| {
                    j.enabled = false;
                    j.linked = None;
                }) {
                    Ok(true) => restores.extend(before),
                    Ok(false) => {}
                    Err(e) => warn!(target: "kage::cron::linked", job = t.name, "could not cancel a tied reminder: {e}"),
                }
            }
            (restores, guard.root.clone())
        };
        info!(target: "kage::cron::linked", event = link.summary, reminders = restores.len(), "tied event deleted — reminders cancelled");
        let undo = if restores.is_empty() {
            None
        } else {
            match linked::push_undo(&root, restores, now) {
                Ok(id) => Some(id),
                Err(e) => {
                    warn!(target: "kage::cron::linked", "undo unavailable: {e:#}");
                    None
                }
            }
        };
        self.post_linked_notice(&linked::notice_gone(link, tied, &tz), undo).await;
    }

    /// The event moved: the calendar check's agent and model decide per
    /// reminder; kage applies it, points every link at the event as it is
    /// now, and posts what it did with ↩️. If no model can answer, nothing
    /// is changed but the links, and the notice asks a person to look.
    async fn linked_event_moved(
        self: &Arc<Self>,
        link: &crate::calendar::EventLink,
        now_event: &crate::calendar::Event,
        tied: &[crate::cron::linked::Tied],
        now: chrono::DateTime<Utc>,
    ) {
        use crate::cron::linked::{self, Action, Outcome};
        let tz = taipei_offset();
        let fresh = crate::calendar::EventLink::to(&link.calendar, now_event);
        let ids: Vec<u32> = tied.iter().map(|t| t.id).collect();
        let reply: Result<String, String> = match crate::calendar::check_spec() {
            None => Err("沒有設定日曆檢查用的模型".to_string()),
            Some(check) => match self.agents.iter().find(|a| a.handle.name == check.agent) {
                None => Err(format!("找不到 {}", check.agent)),
                Some(agent) => {
                    let prompt = linked::build_prompt(
                        link,
                        now_event,
                        tied,
                        &crate::calendar::cron_block(&agent.handle.name, now),
                        &crate::bot::queue::now_line(now),
                        &tz,
                    );
                    let job = CronJob {
                        id: None,
                        name: "calendar-linked-reminders".into(),
                        schedule: Schedule::IntervalSeconds(86_400),
                        agent: check.agent.clone(),
                        prompt: String::new(),
                        notify_only: false,
                        message: None,
                        weekdays: vec![],
                        enabled: true,
                        created_by: Some("kage".into()),
                        description: Some("行程連動檢查".into()),
                        dispatcher: check.dispatcher,
                        model: check.model.clone(),
                        effort: Some(check.effort),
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
                    let dispatcher =
                        resolve_job_dispatcher(&job, &self.dispatcher, self.dispatcher_factory.as_ref(), &self.override_cache)
                            .await;
                    let effort = super::effective_effort(&job, self.effort);
                    info!(target: "kage::cron::linked", event = link.summary, reminders = tied.len(), "tied event moved — asking");
                    // The calendar loop waits for this answer, and nobody else does.
                    crate::bot::turn_control::with_limit(
                        super::turn_limit(&job),
                        dispatcher.dispatch_ephemeral(agent, "owner", &prompt, effort),
                    )
                    .await
                    .map(|r| r.text)
                    .map_err(|e| e.to_string())
                }
            },
        };
        let (decisions, warns, why) = match &reply {
            Ok(text) => {
                let (d, w) = linked::parse_decisions(text, &ids, &tz);
                (Some(d), w, None)
            }
            Err(e) => (None, Vec::new(), Some(e.clone())),
        };
        let mut outcomes: Vec<(linked::Tied, Outcome)> = Vec::new();
        let (restores, root) = {
            let mut guard = self.store.lock().await;
            let mut restores = Vec::new();
            for t in tied {
                let action = decisions
                    .as_ref()
                    .and_then(|d| d.get(&t.id).cloned())
                    .unwrap_or(Action::Keep);
                let before = guard.jobs.iter().find(|j| j.name == t.name).map(|j| linked::Restore {
                    name: j.name.clone(),
                    schedule: j.schedule.clone(),
                    enabled: j.enabled,
                });
                let outcome = match action {
                    Action::Move(to) if to <= now + crate::bot::self_schedule::MIN_DELAY => Outcome::NotMoved { to },
                    Action::Move(to) => Outcome::Moved { from: t.at, to },
                    Action::Cancel => Outcome::Cancelled,
                    Action::Keep => Outcome::Kept,
                };
                let link_now = fresh.clone();
                let applied = guard.modify_job(&t.name, |j| {
                    match &outcome {
                        Outcome::Moved { to, .. } => j.schedule = Schedule::OnceAt(to.to_rfc3339()),
                        Outcome::Cancelled => j.enabled = false,
                        Outcome::Kept | Outcome::NotMoved { .. } => {}
                    }
                    // Point at the event as it is now, so the next pass sees
                    // "same" — and an undo cannot re-trigger it either.
                    j.linked = link_now;
                });
                match applied {
                    Ok(true) => {
                        if matches!(outcome, Outcome::Moved { .. } | Outcome::Cancelled) {
                            restores.extend(before);
                        }
                        outcomes.push((t.clone(), outcome));
                    }
                    Ok(false) => {}
                    Err(e) => warn!(target: "kage::cron::linked", job = t.name, "could not update a tied reminder: {e}"),
                }
            }
            (restores, guard.root.clone())
        };
        let text = match why {
            Some(why) => linked::notice_unjudged(link, now_event, tied, &why, &tz),
            None => linked::notice_moved(link, now_event, &outcomes, &warns, &tz),
        };
        let undo = if restores.is_empty() {
            None
        } else {
            match linked::push_undo(&root, restores, now) {
                Ok(id) => Some(id),
                Err(e) => {
                    warn!(target: "kage::cron::linked", "undo unavailable: {e:#}");
                    None
                }
            }
        };
        self.post_linked_notice(&text, undo).await;
    }

    /// Post a linked-reminder notice where the calendar check posts, with
    /// ↩️ when there is something to undo.
    async fn post_linked_notice(self: &Arc<Self>, text: &str, undo: Option<String>) {
        use teloxide::payloads::SendMessageSetters as _;
        let Some(topic) = crate::calendar::check_spec().map(|c| c.post_to) else {
            warn!(target: "kage::cron::linked", "no calendar_check.post_to — linked-reminder notice dropped");
            return;
        };
        let Some(agent) = self.agents.iter().find(|a| a.handle.name == topic) else {
            warn!(target: "kage::cron::linked", topic, "post_to agent not in config — notice dropped");
            return;
        };
        let mut req = self.bot.send(ChatId(self.owner_chat_id), text.to_string());
        if agent.thread_id > 0 && agent.thread_id <= i32::MAX as i64 {
            req = req.message_thread_id(agent.thread_id as i32);
        }
        if let Some(id) = undo {
            req = req.reply_markup(teloxide::types::InlineKeyboardMarkup::new(vec![vec![
                teloxide::types::InlineKeyboardButton::callback("↩️ 復原", crate::cron::linked::undo_data(&id)),
            ]]));
        }
        match req.await {
            Ok(_) => info!(target: "kage::cron::linked", topic, "linked-reminder notice posted"),
            Err(e) => warn!(target: "kage::cron::linked", "linked-reminder notice not posted: {e}"),
        }
    }

    pub async fn run_calendar_check(self: &Arc<Self>, batch: crate::calendar::ChangeBatch) {
        let check = batch.check.clone();
        let Some(agent) = self.agents.iter().find(|a| a.handle.name == check.agent) else {
            warn!(target: "kage::calendar", agent = check.agent, "calendar check skipped — agent not in config.yaml");
            return;
        };
        let Some(post) = self.agents.iter().find(|a| a.handle.name == check.post_to) else {
            warn!(target: "kage::calendar", agent = check.post_to, "calendar check skipped — post_to agent not in config.yaml");
            return;
        };
        let now = Utc::now();
        let prompt = crate::calendar::build_check_prompt(
            &batch,
            &crate::calendar::cron_block(&agent.handle.name, now),
            &crate::bot::queue::now_line(now),
            &taipei_offset(),
        );
        // A transient job only to reuse the per-job model-override resolver;
        // it is never stored in schedule.yaml.
        let job = CronJob {
            id: None,
            name: "calendar-check".into(),
            schedule: Schedule::OnceAt(now.to_rfc3339()),
            agent: check.agent.clone(),
            prompt: String::new(),
            notify_only: false,
            message: None,
            weekdays: vec![],
            enabled: true,
            created_by: Some("kage".into()),
            description: Some("日曆變動檢查".into()),
            dispatcher: check.dispatcher,
            model: check.model.clone(),
            effort: Some(check.effort),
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
        let dispatcher = resolve_job_dispatcher(
            &job,
            &self.dispatcher,
            self.dispatcher_factory.as_ref(),
            &self.override_cache,
        )
        .await;
        let effort = super::effective_effort(&job, self.effort);
        info!(
            target: "kage::calendar",
            changes = batch.items.len(),
            agent = check.agent,
            "calendar check: dispatching"
        );
        // The calendar loop waits for this answer, and nobody else does.
        let asked = crate::bot::turn_control::with_limit(
            super::turn_limit(&job),
            dispatcher.dispatch_ephemeral(agent, "owner", &prompt, effort),
        )
        .await;
        match asked {
            Ok(response) => {
                if crate::calendar::is_all_clear(&response.text) {
                    info!(target: "kage::calendar", "calendar check: all clear — nothing posted");
                    return;
                }
                let notice = crate::calendar::format_check_notice(&response.text);
                self.send_to_thread(post, &notice).await;
                info!(target: "kage::calendar", post_to = check.post_to, chars = notice.chars().count(), "calendar check: notice posted");
            }
            Err(e) => warn!(target: "kage::calendar", "calendar check dispatch failed: {e}"),
        }
    }

    /// [`Self::send_to_thread`], plus the context needed to fall back to an HTML
    /// attachment when the content overflows what chunking should carry.
    async fn send_to_thread_with_overflow(
        self: &Arc<Self>,
        agent: &LoadedAgent,
        text: &str,
        overflow: Option<(&CronJob, chrono::DateTime<Utc>)>,
        log: Option<CronLogTag<'_>>,
    ) -> Delivery {
        use crate::bot::tg_sender::{SendError, SendTarget, TgSender};
        let raw = text;

        let requested_by = overflow.and_then(|(job, _)| job.requested_by.as_ref());
        let handled = self.handle_agent_markers(agent, text, requested_by).await;
        let HandledReply { text: mut reply, notice, attachments, stray_removed } = handled;

        let quiet = attachments.is_empty() && notice.is_empty() && super::quiet::is_quiet(&reply);

        // The language of what a scheduled turn wrote (`cron::reply_language`).
        // Here because the markers are acted on and the files picked by now:
        // a rewrite sees only the words, and cannot lose or add either. Only
        // with a job behind the text — reminders and kage's own notices pass
        // through this sender too and are nobody's reply.
        let mut superseded: Option<String> = None;
        if let (false, Some((job, _)), Some(check)) = (quiet, overflow, self.reply_language.as_ref()) {
            use super::reply_language::Checked;
            let body = super::quiet::strip_cron_header(&reply);
            let header = &reply[..reply.len() - body.len()];
            match check.check(&agent.handle.name, task_of(job), body).await {
                Checked::AsWritten => {}
                Checked::Rewritten(new) => {
                    superseded = Some(body.to_string());
                    reply = format!("{header}{new}");
                }
                Checked::NotRewritten(note) => reply = format!("{}\n\n{note}", reply.trim_end()),
            }
        }
        if !notice.is_empty() {
            reply = format!("{}\n\n{notice}", reply.trim_end());
        }
        let text = &reply;

        if let Some(tag) = log {
            let shown = if quiet { raw } else { text.as_str() };
            log_cron_turn(
                agent, super::quiet::strip_cron_header(shown), &tag, quiet,
                if quiet { 0 } else { stray_removed },
                superseded.as_deref(),
            );
        }
        if quiet {
            info!(
                target: "kage::cron",
                agent = agent.handle.name,
                "quiet cron reply — not posted"
            );
            return Delivery::Quiet;
        }
        let posted = super::quiet::strip_cron_header(text).to_string();

        // Truncate thread_id (i64) to i32 since teloxide's
        // message_thread_id is u32-bounded i32. thread_id ≤ 0 means
        // "General topic / DM"; we pass no override in that case.
        let thread_id: Option<i32> = if agent.thread_id > 0 && agent.thread_id <= i32::MAX as i64 {
            Some(agent.thread_id as i32)
        } else {
            None
        };
        let target = SendTarget {
            chat_id: ChatId(self.owner_chat_id),
            thread_id,
            // Cron output is unprompted — there is no inbound message to quote.
            reply_to: None,
        };
        let sender = TgSender::new(self.bot.clone());
        let delivery = match sender
            .send_long(&target, "", &format!("[{}]", agent.handle.name), text)
            .await
        {
            Ok(outcome) => {
                // Which messages this scheduled turn put on screen, under the
                // turn's number — so /trace on one of them finds it.
                crate::bot::trace_cmd::record_delivery(
                    &*self.audit,
                    None,
                    &agent.handle.name,
                    target.chat_id.0,
                    &outcome.message_ids(),
                );
                Delivery::Posted(posted)
            }
            Err(SendError::TooLongForChunked { chars, limit }) => {
                warn!(
                    target: "kage::cron",
                    agent = agent.handle.name,
                    chars,
                    limit,
                    "cron reply too long for chunked send — falling back to HTML attachment"
                );
                match overflow {
                    Some((job, started)) => {
                        if self.render_and_send_html(job, agent, text, started).await {
                            Delivery::Posted(posted)
                        } else {
                            Delivery::Failed(posted)
                        }
                    }
                    None => {
                        warn!(target: "kage::cron", agent = agent.handle.name,
                            "no job context for the HTML fallback — report not delivered");
                        Delivery::Failed(posted)
                    }
                }
            }
            // Not necessarily lost: text Telegram refused is parked in
            // tg_outbox and retried (10/27 v6 arrived 41 s later) — unless
            // the caller posts it again itself and left the queue out.
            Err(e) => {
                let next = if crate::bot::tg_sender::retry_queue_left_out() {
                    "not queued; its caller posts it again"
                } else {
                    "refused text is parked for retry"
                };
                warn!(target: "kage::cron", agent = agent.handle.name,
                    "cron reply send failed ({next}): {e}");
                Delivery::Failed(posted)
            }
        };
        self.send_marker_attachments(&target, agent, &attachments, crate::bot::tg_outbox::global()).await;
        delivery
    }

    /// Send the files a cron reply asked for with `[KAGE_SEND_FILE: …]`.
    ///
    /// Stripping the marker without sending would be worse than leaving it on
    /// screen: the marker at least tells him a file was meant to arrive. The
    /// compiler caught exactly that — `attachments` was unused on the first
    /// version of this fix.
    ///
    /// Best-effort per file. One missing path must not cost him the reply that
    /// has already been delivered.
    async fn send_marker_attachments(
        self: &Arc<Self>,
        target: &crate::bot::tg_sender::SendTarget,
        agent: &LoadedAgent,
        paths: &[std::path::PathBuf],
        outbox: Option<&crate::bot::tg_outbox::TgOutbox>,
    ) {
        use crate::bot::outbound::DocumentOutcome;
        for path in paths {
            if !path.is_file() {
                warn!(
                    target: "kage::cron::markers",
                    agent = agent.handle.name,
                    path = %path.display(),
                    "[KAGE_SEND_FILE] pointed at something that is not a file"
                );
                continue;
            }
            match self.bot.send_document(target.chat_id, path, None, target.thread_id, None).await {
                DocumentOutcome::Delivered(_) => info!(
                    target: "kage::cron::markers", path = %path.display(), "cron attachment sent"
                ),
                DocumentOutcome::NotDelivered(e) => {
                    warn!(target: "kage::cron::markers", error = %e, path = %path.display(), "cron attachment failed");
                    if let Some(outbox) = outbox {
                        outbox.record_document(target.chat_id.0, target.thread_id, path, &e);
                    }
                }
                DocumentOutcome::Unknown => self.bot.unknown_document_notice(target.chat_id, target.thread_id, path).await,
            }
        }
    }

    /// Take `[KAGE_SCHEDULE: …]` out of a cron reply, book what it asked for,
    /// and hand back the text the user should actually see.
    ///
    /// Mirrors what `bot::pipeline` does for interactive turns, including the
    /// part that matters most: a rejected booking comes back as a notice for
    /// the caller to put under the reply rather than only logged. An agent
    /// that believes it scheduled a follow-up and did not is the exact failure
    /// this mechanism exists to prevent, and on the cron path nobody is
    /// watching the terminal.
    ///
    /// `already_pending` is 0 for the same reason as the interactive call: the
    /// cap is enforced inside [`CronStore::add_self_scheduled`], against the
    /// real count, under the lock.
    async fn handle_agent_markers(
        self: &Arc<Self>,
        agent: &LoadedAgent,
        text: &str,
        requested_by: Option<&super::Requester>,
    ) -> HandledReply {
        // A `[KAGE_ASK]` still here came from a path that did not relay
        // (pipeline stages, work lists, failure notices): never on screen —
        // stripped, with a line saying whom it meant to ask.
        let (no_ask, unasked) = crate::bot::cross_agent::extract_ask_markers(text);
        let with_note;
        let text = if unasked.is_empty() {
            text
        } else {
            with_note = crate::bot::cross_agent::append_unasked_note(
                &no_ask,
                &unasked,
                "排程的這條路徑不支援跨 agent 詢問",
            );
            with_note.as_str()
        };
        let processed = crate::bot::agent_reply::process(
            text,
            Utc::now(),
            0,
            Some(agent.handle.repo_path.as_path()),
        );
        let cleaned = processed.text;
        let stray_removed = processed.stray_removed;
        let attachments = processed.attachments;
        let notes = processed.remembered;
        if !notes.is_empty() {
            match crate::bot::pipeline::append_memory_notes(&agent.handle.repo_path, &notes) {
                Ok(()) => info!(
                    target: "kage::cron::markers",
                    agent = agent.handle.name,
                    count = notes.len(),
                    "wrote notes the agent asked to remember during a cron turn"
                ),
                Err(e) => warn!(
                    target: "kage::cron::markers",
                    agent = agent.handle.name,
                    "could not write [KAGE_REMEMBER] notes: {e}"
                ),
            }
        }
        let requests = processed.scheduled;
        if requests.is_empty() && processed.schedule_rejects.is_empty() {
            return HandledReply { text: cleaned, notice: String::new(), attachments, stray_removed };
        }

        let mut rejects = processed.schedule_rejects;
        {
            let mut guard = self.store.lock().await;
            for req in &requests {
                match guard.apply_self_request(&agent.handle.name, req, requested_by) {
                    Ok(crate::cron::SelfOutcome::Booked) => info!(
                        target: "kage::cron::self_schedule",
                        agent = agent.handle.name,
                        plain_text = req.notify_only,
                        at = %req.at,
                        "booked a follow-up the agent asked for during a cron turn"
                    ),
                    Ok(crate::cron::SelfOutcome::Cancelled { id, name }) => info!(
                        target: "kage::cron::self_schedule",
                        agent = agent.handle.name,
                        id,
                        job = name,
                        "agent cancelled its own pending job during a cron turn"
                    ),
                    // Refused cancellation: reaches him like any other reject.
                    Ok(crate::cron::SelfOutcome::Refused(r)) => rejects.push(r),
                    // Over the per-agent cap. Same class of outcome as a
                    // malformed marker, so it reaches him the same way.
                    Ok(crate::cron::SelfOutcome::OverCap) => {
                        rejects.push(crate::bot::self_schedule::ScheduleReject::TooMany)
                    }
                    Err(e) => warn!(
                        target: "kage::cron::self_schedule",
                        agent = agent.handle.name,
                        "could not persist a self-scheduled follow-up: {e}"
                    ),
                }
            }
        }

        let notice = crate::bot::self_schedule::describe_rejects(&rejects);
        HandledReply { text: cleaned, notice, attachments, stray_removed }
    }

    /// Render `content` into a Claude-styled HTML document (via sonnet) and send
    /// it as a TG attachment to `agent`'s thread. Shared by the dispatch and
    /// pipeline paths. ENTIRELY non-fatal: every failure — render dispatch,
    /// non-HTML output, write, or the `send_document` upload — is `warn!` +
    /// audited (`kind = render_html`, `ok = false`) and nothing more. The
    /// plain-text report has already been delivered before this runs.
    async fn render_and_send_html(
        self: &Arc<Self>,
        job: &CronJob,
        agent: &LoadedAgent,
        content: &str,
        started: chrono::DateTime<Utc>,
    ) -> bool {
        let started_tw = started.with_timezone(&taipei_offset());
        // kage's own typesetting: the job's limit is for the turn that wrote
        // the report, and that turn may still be running.
        let outcome = crate::bot::turn_control::beside(
            crate::bot::job_limit::DEFAULT,
            super::render::render_html_report(
                content,
                &job.name,
                agent,
                self.effort,
                started_tw,
                job.render_model.as_deref(),
                self.reply_language.as_ref().map_or(super::render::DEFAULT_LANGUAGE, |c| c.page_language()),
                &self.dispatcher,
                self.dispatcher_factory.as_ref(),
                &self.override_cache,
            ),
        )
        .await;

        match outcome {
            super::render::RenderResult::Rendered { rel_path, abs_path } => {
                let caption = format!("📄 {} 報告（HTML 版）", job.name);
                match self.send_document_to_thread(agent, &abs_path, &caption).await {
                    Ok(()) => {
                        info!(
                            target: "kage::cron",
                            job = job.name,
                            path = %rel_path,
                            "render_html delivered"
                        );
                        self.audit_render(job, true, Some(&rel_path), None, started);
                        true
                    }
                    Err(e) => {
                        warn!(
                            target: "kage::cron",
                            job = job.name,
                            "render_html send_document failed (non-fatal): {e}"
                        );
                        self.audit_render(job, false, Some(&rel_path), Some(&e), started);
                        false
                    }
                }
            }
            super::render::RenderResult::Failed(reason) => {
                warn!(
                    target: "kage::cron",
                    job = job.name,
                    "render_html failed (non-fatal): {reason}"
                );
                self.audit_render(job, false, None, Some(&reason), started);
                false
            }
        }
    }

    /// Upload `path` as a document to `agent`'s forum thread with `caption`.
    /// Mirrors [`Self::send_to_thread`]'s thread-id handling. Returns a stringy
    /// error so the caller can audit it (the render path treats it as non-fatal).
    async fn send_document_to_thread(
        self: &Arc<Self>,
        agent: &LoadedAgent,
        path: &Path,
        caption: &str,
    ) -> Result<(), String> {
        use crate::bot::outbound::DocumentOutcome;
        let thread_id: Option<i32> = if agent.thread_id > 0 && agent.thread_id <= i32::MAX as i64 {
            Some(agent.thread_id as i32)
        } else {
            None
        };
        let chat = ChatId(self.owner_chat_id);
        match self.bot.send_document(chat, path, Some(caption), thread_id, None).await {
            DocumentOutcome::Delivered(_) => Ok(()),
            DocumentOutcome::NotDelivered(e) => Err(e.to_string()),
            DocumentOutcome::Unknown => {
                self.bot.unknown_document_notice(chat, thread_id, path).await;
                Err("document receipt unknown".into())
            }
        }
    }

    /// Write one `render_html` audit row. Success (`ok = true`) carries the
    /// written file path; any failure (`ok = false`) carries the reason and is
    /// tagged as an anomaly, matching the `cron_fire` / `cron_fire_failed`
    /// event-type split.
    fn audit_render(
        self: &Arc<Self>,
        job: &CronJob,
        ok: bool,
        path: Option<&str>,
        error: Option<&str>,
        started: chrono::DateTime<Utc>,
    ) {
        let _ = self.audit.append(&AuditEvent {
            ts: started,
            event_type: if ok {
                EventType::Dispatch
            } else {
                EventType::Anomaly
            },
            agent: Some(job.agent.clone()),
            source_role: Some("cron".to_string()),
            data: serde_json::json!({
                "kind": "render_html",
                "job": job.name,
                "ok": ok,
                "path": path,
                "error": error,
            }),
        });
    }
}

/// [`agent_reminders_of`] over a store, with its `pauses.yaml`: a reminder
/// paused for (or skipped on) its day will not go out, so it covers nothing
/// (codex review #358). A pauses file that cannot be read counts as no
/// pauses — the scheduler fails open the same way and sends the job.
pub fn agent_reminders_in(store: &crate::cron::CronStore) -> Vec<crate::calendar::AgentReminder> {
    let paused: std::collections::HashSet<(u32, chrono::NaiveDate)> = match crate::cron::pauses::PauseStore::load(&store.root) {
        Ok(p) => p
            .file
            .pauses
            .iter()
            .map(|e| (e.job_id, e.date))
            .chain(p.file.consumed.iter().map(|e| (e.job_id, e.date)))
            .collect(),
        Err(_) => Default::default(),
    };
    agent_reminders_of(&store.jobs, &paused)
}

/// Pure part of [`CronScheduler::agent_reminders`]: tied `say=` jobs that
/// are live, or fired AND known to have arrived (its ✅／⏰ record exists only
/// when Telegram took the message — codex review #358 round 2: a failed send
/// still stamps `fired_at`); not paused on their Taipei day.
pub fn agent_reminders_of(
    jobs: &[CronJob],
    paused: &std::collections::HashSet<(u32, chrono::NaiveDate)>,
) -> Vec<crate::calendar::AgentReminder> {
    let tz = taipei_offset();
    jobs.iter()
        .filter(|j| j.notify_only && ((j.enabled && j.fired_at.is_none()) || (j.fired_at.is_some() && j.ack.is_some())))
        .filter_map(|j| {
            let link = j.linked.as_ref()?;
            let crate::cron::Schedule::OnceAt(raw) = &j.schedule else { return None };
            let at = crate::cron::parse_once_at(raw).ok()?;
            if let Some(id) = j.id {
                if paused.contains(&(id, at.with_timezone(&tz).date_naive())) {
                    return None;
                }
            }
            Some(crate::calendar::AgentReminder { event_id: link.event_id.clone(), at })
        })
        .collect()
}

pub async fn resolve_job_dispatcher(
    job: &CronJob,
    fallback: &Arc<dyn AgentDispatcher>,
    factory: Option<&DispatcherFactory>,
    cache: &OverrideCache,
) -> Arc<dyn AgentDispatcher> {
    let crate::bot::job_tier::OwnModel::Pinned(kind, model) = job.own_model() else {
        return fallback.clone();
    };
    resolve_dispatcher_for(kind, model, fallback, factory, cache).await
}

/// Resolve a dispatcher for a `(kind, raw_model)` pair — the shared core of
/// per-job ([`resolve_job_dispatcher`]) and per-pipeline-stage resolution.
///
/// `raw_model` is the operator's verbatim string (a concrete id/alias, or the
/// `latest` sentinel). Cache key is `(kind, raw_model)` so N stages/jobs
/// sharing a combination reuse ONE instance (a codex-app-server instance
/// spawns a child process — never build per fire). On a cache miss the raw
/// value is resolved via
/// [`crate::bot::model_catalog::resolve_model_field`]: a pinned id is passed
/// to the factory, `latest` for codex omits the model (`None`). Build error /
/// no factory → fail-open to `fallback`.
pub async fn resolve_dispatcher_for(
    kind: crate::config::DispatcherKind,
    raw_model: &str,
    fallback: &Arc<dyn AgentDispatcher>,
    factory: Option<&DispatcherFactory>,
    cache: &OverrideCache,
) -> Arc<dyn AgentDispatcher> {
    let key = (kind, raw_model.to_string());
    let mut cache = cache.lock().await;
    if let Some(d) = cache.get(&key) {
        return d.clone();
    }
    let Some(factory) = factory else {
        warn!(
            target: "kage::cron",
            ?kind,
            model = %raw_model,
            "dispatcher override set but no factory configured — using router"
        );
        return fallback.clone();
    };
    let model_arg = match crate::bot::model_catalog::resolve_model_field(kind, raw_model) {
        crate::bot::model_catalog::ModelExpr::Pinned(id) => Some(id),
        crate::bot::model_catalog::ModelExpr::VendorDefault => None,
    };
    match factory(kind, model_arg.clone()).await {
        Ok(d) => {
            info!(
                target: "kage::cron",
                ?kind,
                model = %raw_model,
                resolved = ?model_arg,
                "built dispatcher (cached for reuse)"
            );
            cache.insert(key, d.clone());
            d
        }
        Err(e) => {
            warn!(
                target: "kage::cron",
                ?kind,
                model = %raw_model,
                "dispatcher build failed — fail-open to router: {e}"
            );
            fallback.clone()
        }
    }
}

/// Scan the store for the soonest due job. Returns either:
/// - `(Some(job), Duration::ZERO)` — `job` is due *now* (or earlier);
///   caller should fire immediately.
/// - `(None, sleep_for)` — nothing due; sleep `sleep_for` and re-scan.
///   `sleep_for` is the minimum of (time-to-next-job, heartbeat max).
/// A reminder gets the buttons only when it goes out as one plain message —
/// a long one or one carrying kage markers takes the normal sender (which
/// splits and strips) without them.
fn worklist_running(set: &HashMap<String, Option<u32>>, job: &CronJob) -> bool {
    set.contains_key(&job.name) || job.id.is_some_and(|id| set.values().any(|stored| *stored == Some(id)))
}

fn claim_worklist(set: &std::sync::Mutex<HashMap<String, Option<u32>>>, job: &CronJob) -> bool {
    let mut set = set.lock().unwrap_or_else(|p| p.into_inner());
    if worklist_running(&set, job) {
        return false;
    }
    set.insert(job.name.clone(), job.id);
    true
}

/// Longest a verify command may run (cargo test + release checks + mutants).
pub const WORKLIST_VERIFY_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

/// 重啟／重新建置進行中，工作清單多久看一次能不能開始下一項。
const WORKLIST_GATE_POLL: Duration = Duration::from_secs(5);

/// 工作清單要開始做一項（派工）之前（審查第 1 輪 ⑥）：重啟或重新建置進行中（含編譯
/// 中）就先等，不開新的一項——這一項在清單檔裡已經標成「進行中」，真的重啟了，開機後
/// `resume_worklists` 從這一項接著做；這次取消就照常開始。等的時候不算工作，排空不等
/// 它。開始之後登記成「還在處理」（回傳的 guard 丟掉才移除），排空會等它做完。
/// 先登記再看門：門若剛好在兩者之間關上，排空也看得到它。沒有閘門（測試）回 `None`。
async fn worklist_item_starts(
    gate: Option<&crate::bot::restart_gate::RestartGate>,
    job: &str,
    poll: Duration,
) -> Option<crate::bot::restart_gate::WorkGuard> {
    use crate::bot::restart_gate::Work;
    let gate = gate?;
    loop {
        let work = gate.start_work(Work::Worklist(job.to_string()), Utc::now());
        if !gate.in_progress() {
            return Some(work);
        }
        drop(work);
        time::sleep(poll).await;
    }
}

/// Run one item's verify command under `bash -c` in `dir`; stdout + stderr
/// come back together. Timeout or a failure to start → `exit: None`.
pub async fn run_verify(cmd: &str, dir: &Path, timeout: Duration) -> super::worklist::VerifyResult {
    use super::worklist::VerifyResult;
    let child = tokio::process::Command::new("bash")
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .kill_on_drop(true)
        .output();
    match time::timeout(timeout, child).await {
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            let err = String::from_utf8_lossy(&out.stderr);
            if !err.trim().is_empty() {
                text.push_str("\n--- stderr ---\n");
                text.push_str(&err);
            }
            VerifyResult { exit: out.status.code(), output: text }
        }
        Ok(Err(e)) => VerifyResult { exit: None, output: format!("verify 無法執行：{e}") },
        Err(_) => VerifyResult { exit: None, output: format!("verify 超過 {} 分鐘，已中止", timeout.as_secs() / 60) },
    }
}

/// The real world for [`super::worklist::run_worklist`].
struct SchedulerWorklistEnv {
    sched: Arc<CronScheduler>,
    job: CronJob,
    agent: LoadedAgent,
    verify_dir: std::path::PathBuf,
    /// How long one go at an item may run ([`super::turn_limit`]).
    limit: Duration,
    trigger: RunTrigger,
    /// 派工成功之後，這一項的「還在處理」登記放這裡（審查第 2 輪 ④）：派工回來、清單
    /// 存檔、還沒進驗證的那一下，排空也要看得到它，不然重啟會中斷這一項、開機後再派一次。
    /// 驗證回來到清單存「完成」之間也一樣（Review ）。等下一次（sleep_until）、
    /// 下一次派工前、清單跑完（env 收掉）才放。
    handoff: std::sync::Mutex<Option<crate::bot::restart_gate::WorkGuard>>,
}

impl SchedulerWorklistEnv {
    fn take_handoff(&self) -> Option<crate::bot::restart_gate::WorkGuard> {
        self.handoff.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    /// 放掉派工留下的登記。等門（下一次派工）或等時間之前一定要先放：拿著它等，
    /// 排空會等這一項、這一項又等門開，兩邊互卡。
    fn release_handoff(&self) {
        drop(self.take_handoff());
    }
}

#[async_trait::async_trait]
impl super::worklist::WorklistEnv for SchedulerWorklistEnv {
    async fn dispatch(&self, item: &super::worklist::WorkItem, prompt: &str) -> Result<String, String> {
        self.release_handoff();
        let work = worklist_item_starts(self.sched.restart_gate.as_ref(), &self.job.name, WORKLIST_GATE_POLL).await;
        // The item's tier goes through the same path as a `tier:` job: a
        // probe job carrying only the tier, so nothing else of the list job
        // (it has no model/effort of its own) can override it.
        let mut probe = self.job.clone();
        probe.tier = item.tier;
        probe.dispatcher = None;
        probe.model = None;
        probe.effort = None;
        let (tier_model, tier_effort) = self.sched.tier_choice(&probe).await;
        let dispatcher = match &tier_model {
            Some((kind, model)) => {
                resolve_dispatcher_for(
                    *kind,
                    model,
                    &self.sched.dispatcher,
                    self.sched.dispatcher_factory.as_ref(),
                    &self.sched.override_cache,
                )
                .await
            }
            None => self.sched.dispatcher.clone(),
        };
        let effort = tier_effort.unwrap_or(self.sched.effort);
        let started = Utc::now();
        let text = format!(
            "{now}{limit}{rules}{prompt}",
            now = crate::bot::queue::now_line(started),
            limit = crate::bot::job_limit::prompt_line(crate::bot::job_limit::Timed::Item, self.limit, started),
            rules = crate::bot::rules_sync::card_only(&self.agent.handle.name),
        );
        // The list runs in a task of its own, outside the fire that started it.
        let turn = dispatcher.dispatch_ephemeral(&self.agent, "owner", &text, effort);
        let reply = crate::bot::turn_control::with_limit(self.limit, turn)
            .await
            .map(|r| r.text)
            .map_err(|e| e.to_string());
        if reply.is_ok() {
            // 派工回來到驗證之間（清單存檔）也還在做這一項：登記交給 env 保管。
            *self.handoff.lock().unwrap_or_else(|p| p.into_inner()) = work;
        }
        reply
    }

    async fn verify(&self, item: &super::worklist::WorkItem) -> super::worklist::VerifyResult {
        // 派工做完緊接著的驗證是同一項的後半：不等門（等了就得重做派工），但排空要等它。
        // 派工留下的那份登記拿到這裡，換成驗證自己的那份。驗證回來也不放（Review ）：
        // 清單還沒把這一項存成「完成」就重啟，開機會再做一次——放回 env，下一次派工
        // （等門前）、等時間、清單跑完才放，中間沒有空檔。
        use crate::bot::restart_gate::Work;
        let _handed_over = self.take_handoff();
        let work = self.sched.restart_gate.as_ref().map(|g| g.start_work(Work::Worklist(self.job.name.clone()), Utc::now()));
        let result = run_verify(&item.verify, &self.verify_dir, WORKLIST_VERIFY_TIMEOUT).await;
        *self.handoff.lock().unwrap_or_else(|p| p.into_inner()) = work;
        result
    }

    fn quota(&self) -> Option<crate::bot::quota::QuotaSnapshot> {
        let vendor = self.sched.dispatcher.quota_vendor_for(&self.agent.handle.name)?;
        crate::bot::quota::latest(vendor.key())
    }

    fn now(&self) -> chrono::DateTime<Utc> {
        Utc::now()
    }

    fn trigger(&self) -> RunTrigger {
        self.trigger
    }

    async fn sleep_until(&self, t: chrono::DateTime<Utc>) {
        // 等額度、重試或報告時間的時候不算在做這一項。
        self.release_handoff();
        if let Ok(d) = (t - Utc::now()).to_std() {
            time::sleep(d).await;
        }
    }

    async fn send_report(&self, text: &str) -> bool {
        let tag = CronLogTag { job: &self.job.name, kind: "worklist", model: None };
        !self.sched.send_to_thread_with_overflow(&self.agent, text, None, Some(tag)).await.is_quiet()
    }
}

fn fits_one_message(text: &str) -> bool {
    text.chars().count() <= crate::bot::tg_sender::MAX_CHARS_PER_MSG && !text.contains("[KAGE_")
}

fn held_while_restarting(jobs: &[CronJob]) -> impl Iterator<Item = String> + '_ {
    jobs.iter().filter(|j| !j.notify_only).map(|j| j.name.clone())
}

/// 重啟進行中已經到點、卻因此先不觸發的排程（`flying`＝真的在跑的，不算）。
fn due_but_held(
    store: &CronStore,
    now: chrono::DateTime<Utc>,
    flying: &std::collections::HashSet<String>,
) -> Vec<crate::bot::restart_gate::DeferredJob> {
    store
        .jobs
        .iter()
        .filter(|j| !j.notify_only && !flying.contains(&j.name))
        .filter_map(|j| {
            let due = store.next_due(j, now).filter(|d| *d <= now)?;
            Some(crate::bot::restart_gate::DeferredJob { name: j.name.clone(), agent: j.agent.clone(), due_at: due })
        })
        .collect()
}

fn next_due_job_synced(
    store: &mut CronStore,
    now: chrono::DateTime<Utc>,
    flying: &std::collections::HashSet<String>,
    flying_ids: &std::collections::HashSet<u32>,
) -> (Option<CronJob>, Duration) {
    if let Err(e) = store.sync_external_edits() {
        warn!(
            target: "kage::cron",
            "schedule.yaml re-read before picking a due job failed — using the in-memory copy: {e}"
        );
    }
    next_due_job_skipping(store, now, flying, flying_ids)
}

fn next_due_job_skipping(
    store: &CronStore,
    now: chrono::DateTime<Utc>,
    flying: &std::collections::HashSet<String>,
    flying_ids: &std::collections::HashSet<u32>,
) -> (Option<CronJob>, Duration) {
    let mut soonest: Option<(CronJob, chrono::DateTime<Utc>)> = None;
    for job in &store.jobs {
        if flying.contains(&job.name) || job.id.is_some_and(|id| flying_ids.contains(&id)) {
            continue;
        }
        if let Some(due) = store.next_due(job, now) {
            match &soonest {
                Some((_, t)) if *t <= due => {}
                _ => soonest = Some((job.clone(), due)),
            }
        }
    }
    match soonest {
        Some((job, due)) if due <= now => (Some(job), Duration::ZERO),
        Some((_, due)) => {
            let delta = due - now;
            let secs = delta.num_seconds().max(1) as u64;
            (None, Duration::from_secs(secs).min(HEARTBEAT_MAX_SLEEP))
        }
        None => (None, HEARTBEAT_MAX_SLEEP),
    }
}

/// Append one free-form notice (one or more lines) to the agent's
/// `memory/briefs/.pending-notices`, read once by its next interactive turn.
/// Best-effort like [`append_pending_notice`].
pub fn append_notice_line(repo: &Path, text: &str) {
    use std::io::Write;
    let path = crate::kokoro::repo_files::PENDING_NOTICES.path(repo);
    if path.parent().is_some_and(|d| std::fs::create_dir_all(d).is_err()) {
        warn!(target: "kage::cron", "briefs dir create failed (notice dropped)");
        return;
    }
    let when = Utc::now().with_timezone(&taipei_offset()).format("%Y-%m-%d %H:%M");
    let line = format!("{when} {}\n", text.trim_end());
    let ok = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = ok {
        warn!(target: "kage::cron", "pending-notices append failed (notice dropped): {e}");
    }
}

/// The line posted when a scheduled turn hits its timeout and is stopped.
/// Plain text: it goes out through `send_to_thread`, never through a model.
/// `stopped`: `Some(true)` the dispatcher killed it, `Some(false)` it cannot
/// (codex app-server today), `None` the kind could not be told.
fn cron_control_notice(job: &str, error: &crate::bot::dispatcher::DispatchError) -> Option<String> {
    use crate::bot::dispatcher::DispatchError;
    match error {
        DispatchError::StopUnconfirmed { .. } => Some(format!(
            "⚠️ 排程「{job}」中斷未獲確認，執行端可能仍在工作；這個 agent 暫停接新工作，直到確認停止。\n{error}")),
        DispatchError::Cancelled(_) => Some(format!("⏹ 排程「{job}」{error}")),
        DispatchError::Backend { message, .. }
            if message.starts_with(crate::bot::codex_app_server::REVIEW_STOPPED_PREFIX) =>
        {
            crate::bot::failure_text::explain(error).map(|text| format!("排程「{job}」\n{text}"))
        }
        _ => None,
    }
}

fn cron_timeout_notice(
    job_name: &str,
    elapsed_ms: i64,
    stopped: Option<bool>,
    brief: Option<&str>,
    partial: Option<(&str, &str)>,
) -> String {
    let minutes = (elapsed_ms.max(0) + 30_000) / 60_000;
    let state = match stopped {
        Some(true) => "已經停掉",
        Some(false) => "kage 不再等它，但這種接法停不掉，那個回合可能還在背景跑完（輸出不會送出）",
        None => "kage 不再等它，不確定背景有沒有停掉",
    };
    let mut text = format!(
        "⏱️ 排程「{job_name}」跑了 {minutes} 分鐘到時間上限，{state}。\n\
         它最後的回覆和裡面排的後續（KAGE_SCHEDULE 等）都沒有生效。"
    );
    match brief {
        Some(path) => text.push_str(&format!("\n已寫出的報告：{path}")),
        None => text.push_str("\n報告檔沒有寫出來。"),
    }
    if let Some((path, tail)) = partial {
        text.push_str(&format!("\n做到一半的內容在 {path}"));
        if !tail.trim().is_empty() {
            text.push_str(&format!("，最後幾行：\n{tail}"));
        }
    }
    text
}

/// What `job` asked for, in its own words: the stage that wrote the final
/// reply when it is a pipeline.
fn task_of(job: &CronJob) -> &str {
    match job.pipeline.as_ref().and_then(|p| p.stages.last()) {
        Some(last) => &last.prompt,
        None => &job.prompt,
    }
}

/// The task prompt for the `[KAGE_ASK]` second round: the same text without
/// the mid-turn send instruction, since that round has no outlet to send through.
fn relay_base_prompt(prompt: &str, midway_hint: &str) -> String {
    if midway_hint.is_empty() { prompt.to_string() } else { prompt.replacen(midway_hint, "", 1) }
}

/// Append a cron-completion notice line to
/// `<repo>/memory/briefs/.pending-notices`. The next real user turn reads then
/// clears this file (see pipeline's `format_cron_notices`) and prepends the
/// notices to the agent's prompt. Best-effort: creates the briefs dir if
/// missing and only warns on failure — a lost notice is acceptable because the
/// brief + `INDEX.md` are the durable record. `when` is already in Taiwan time.
fn append_pending_notice(
    repo: &Path,
    when: chrono::DateTime<chrono::FixedOffset>,
    job_name: &str,
    brief_path: &str,
) {
    use std::io::Write;
    let path = crate::kokoro::repo_files::PENDING_NOTICES.path(repo);
    if let Err(e) = path.parent().map_or(Ok(()), std::fs::create_dir_all) {
        warn!(
            target: "kage::cron",
            job = job_name,
            "briefs dir create failed (completion notice dropped): {e}"
        );
        return;
    }
    let line = format!(
        "{} cron「{job_name}」完成 → {brief_path}\n",
        when.format("%Y-%m-%d %H:%M"),
    );
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(mut f) => {
            if let Err(e) = f.write_all(line.as_bytes()) {
                warn!(
                    target: "kage::cron",
                    job = job_name,
                    "pending-notices append failed (completion notice dropped): {e}"
                );
            }
        }
        Err(e) => {
            warn!(
                target: "kage::cron",
                job = job_name,
                "pending-notices open failed (completion notice dropped): {e}"
            );
        }
    }
}

/// What [`log_cron_turn`] needs besides the text.
#[derive(Debug, Clone, Copy)]
struct CronLogTag<'a> {
    job: &'a str,
    kind: &'a str,
    model: Option<&'a str>,
}

/// Write one scheduled reply into the agent's conversation log. Best-effort:
/// the reply is already (or deliberately not) on screen; a failed log line is
/// a warning, never a lost reply.
fn log_cron_turn(
    agent: &LoadedAgent,
    text: &str,
    tag: &CronLogTag<'_>,
    quiet: bool,
    stray_removed: usize,
    superseded: Option<&str>,
) {
    let turn = crate::bot::pipeline::CronTurn { job: tag.job, kind: tag.kind, model: tag.model, quiet, stray_removed, superseded };
    if let Err(e) = crate::bot::pipeline::append_cron_turn(&agent.handle.repo_path, text, &turn) {
        warn!(target: "kage::cron", agent = agent.handle.name, job = tag.job, "cron reply not written to conversation log: {e}");
    }
}


/// 「還在等」通知：一個排程被擋超過 [`super::ready::WAIT_NOTICE_AFTER`] 時，
/// 在它的話題貼一次。
fn long_wait_notice(job: &CronJob, since: chrono::DateTime<Utc>, waiting_for: &str) -> String {
    let id = job.id.map(|n| format!("#{n} ")).unwrap_or_default();
    let title = crate::bot::joblist_view::job_title(job);
    let since = since.with_timezone(&super::taipei_offset()).format("%m/%d %H:%M");
    format!(
        "⏳ 排程 {id}「{title}」從 {since} 起一直沒開始，已經等超過 12 小時。\n\
         還在等：{waiting_for}\n\
         kage 會繼續每 5 分鐘看一次、條件好了就開始；不需要了可以在 /joblist 取消。"
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn uncertain_stop_and_user_cancel_get_scheduled_notices() {
        use crate::bot::dispatcher::DispatchError;
        let notice=super::cron_control_notice("night",&DispatchError::StopUnconfirmed { agent:"probe".into(),message:"no completed event".into() }).unwrap();
        assert!(notice.contains("可能仍在工作") && notice.contains("暫停接新工作"));
        assert!(super::cron_control_notice("night",&DispatchError::Cancelled("probe".into())).unwrap().contains("已中斷"));
        assert!(super::cron_control_notice("night",&DispatchError::Timeout("probe".into())).is_none());
        assert!(super::cron_control_notice("night",&DispatchError::Backend { agent:"probe".into(),message:"unrelated".into() }).is_none());
        let stopped=format!("{}\n・`rm -rf /srv/photos`（風險極高）",crate::bot::codex_app_server::REVIEW_STOPPED_PREFIX);
        let notice=super::cron_control_notice("night",&DispatchError::Backend { agent:"probe".into(),message:stopped }).unwrap();
        assert!(notice.contains("排程「night」") && notice.contains("rm -rf /srv/photos"),"{notice}");
        let body=include_str!("scheduler.rs").split("#[cfg(test)]").next().unwrap().lines()
            .filter(|l|!l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        assert!(body.contains(&["if let Some(notice) = ", "cron_control_notice(&job.name, &e)"].concat()));
        assert!(body.contains(&["self.send_to_thread(agent, ", "&notice).await;"].concat()));
    }
    /// A scheduled turn must run inside the mid-turn outlet, deliver each
    /// piece through the one shared sender, keep "quiet" from hiding a turn
    /// that already spoke, and tell a second round what was already posted.
    #[test]
    fn a_scheduled_turn_posts_its_midway_pieces_through_the_shared_sender() {
        let code = include_str!("scheduler.rs").split(&["#[cfg(", "test)]"].concat()).next().unwrap().lines()
            .map(|l| l.find("//").map_or(l, |i| &l[..i])).collect::<Vec<_>>().join("\n");
        let f = &code[code.find("async fn fire_dispatch").expect("fire_dispatch")..];
        let f = &f[..f.find("\n    async fn ").unwrap_or(f.len())];
        let run = f.find(&["bot::midway::", "run_with_midway("].concat()).expect("回合要包在中途送出裡");
        let turn = f.find(".dispatch_ephemeral(").expect("the turn");
        let send = f.find(&["this.send_to_thread_with_overflow(agent, ", "&segment,"].concat()).expect("每一段走共用的送出函式");
        assert!(run < turn && turn < send, "順序：包住回合、再送段");
        assert!(f.contains(&["\"quiet\": !sent && ", "midway_sent.is_empty()"].concat()), "已中途送過就不算安靜");
        assert!(f.contains(&["&", "relay_prompt,"].concat()), "第二輪整合要拿到已送出的段");
        // 要回合末處理的標記（問別的 agent）：中途不送、併進最後回覆讓 relay 看得到。
        assert!(f.contains(&["cross_agent::extract_ask", "_markers(segment)"].concat()), "含 ASK 的段要被留住");
        let fold = f.find(&["midway_deferred", ".join("].concat()).expect("留住的段併進最後回覆");
        let relay = f.find("relay_for_scheduled_turn(").expect("relay");
        assert!(fold < relay, "併入要在 relay 之前");
    }
    #[test]
    fn the_second_round_prompt_drops_the_midway_instruction() {
        let hint = crate::bot::midway::PROMPT_HINT;
        let p = format!("前言。{hint}\n任務");
        assert_eq!(relay_base_prompt(&p, hint), "前言。\n任務");
        assert_eq!(relay_base_prompt(&p, ""), p, "沒有提示就原樣");
    }
    /// 呼叫點：整合那一輪拿到的是去掉中途送出指示的提示，不是原 prompt。
    #[test]
    fn fire_dispatch_hands_the_relay_a_prompt_without_the_midway_hint() {
        let code = include_str!("scheduler.rs").split(&["#[cfg(", "test)]"].concat()).next().unwrap().lines()
            .map(|l| l.find("//").map_or(l, |i| &l[..i])).collect::<Vec<_>>().join("\n");
        let f = &code[code.find("async fn fire_dispatch").expect("fire_dispatch")..];
        let f = &f[..f.find("\n    async fn ").unwrap_or(f.len())];
        assert!(f.contains(&["relay_base_prompt(&", "prompt, "].concat()), "relay 的基底提示要去掉中途送出指示");
        assert!(!f.contains(&["prompt", ".clone()\n        } else"].concat()), "不能再直接拿原 prompt 給 relay");
    }
    #[test]
    fn timeout_notice_points_at_the_partial_output() {
        let n = cron_timeout_notice(
            "j",
            0,
            Some(true),
            None,
            Some(("/d/turns/c1.partial", "[工具 Bash] cargo test\n修到第二條")),
        );
        assert!(n.contains("做到一半的內容在 /d/turns/c1.partial"), "{n}");
        assert!(n.contains("修到第二條"), "{n}");
        let none = cron_timeout_notice("j", 0, Some(true), None, None);
        assert!(!none.contains("做到一半"), "{none}");
    }

    #[test]
    fn timeout_notice_says_what_was_lost_and_where_the_report_is() {
        let n = cron_timeout_notice("self-總管-1101-2330", 3_601_000, Some(true), Some("memory/briefs/x.md"), None);
        assert!(n.contains("self-總管-1101-2330"), "{n}");
        assert!(n.contains("60 分鐘"), "{n}");
        assert!(n.contains("已經停掉"), "{n}");
        assert!(n.contains("都沒有生效"), "{n}");
        assert!(n.contains("memory/briefs/x.md"), "{n}");
        // Review round 1: a dispatcher that cannot stop must not claim it did.
        let cannot = cron_timeout_notice("j", 0, Some(false), None, None);
        assert!(!cannot.contains("已經停掉") && cannot.contains("可能還在背景"), "{cannot}");
        let unknown = cron_timeout_notice("j", 0, None, None, None);
        assert!(!unknown.contains("已經停掉") && unknown.contains("不確定"), "{unknown}");
        let none = cron_timeout_notice("j", 0, Some(true), None, None);
        assert!(none.contains("報告檔沒有寫出來"), "{none}");
        assert!(!none.contains("memory/"), "{none}");
    }

    /// Call site: the cron failure branch must post the notice on a timeout,
    /// and only after checking the brief exists. Testing the formatter alone
    /// stays green if nobody calls it.
    #[test]
    fn cron_timeout_branch_posts_the_notice() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        let failed = body.find("\"kind\": \"cron_fire_failed\"").expect("失敗分支");
        let tail = &body[failed..];
        let end = tail.find("\n    /// ").unwrap_or(tail.len());
        let branch = &tail[..end];
        let gate = branch
            .find("matches!(e, crate::bot::dispatcher::DispatchError::Timeout(_))")
            .expect("逾時要分出來通知");
        let ran = branch.find("Arc::as_ptr(&self.dispatcher)").expect("要看實際跑的是不是 router（覆寫建構失敗會退回）");
        let contract = branch.find("crate::bot::vendor::Vendor::timeout_stop(k)").expect("停沒停要問廠商契約");
        assert!(gate < ran && ran < contract, "先認出實際跑的 dispatcher 再問契約");
        let exists = branch.find(".join(&brief_path).is_file()").expect("送出前查報告存不存在");
        assert!(gate < contract && contract < exists, "契約要在組通知前問");
        let make = branch.find("cron_timeout_notice(").expect("要組通知");
        let send = make + branch[make..].find("self.send_to_thread(agent, &notice)").expect("要真的發");
        assert!(gate < exists && exists < make && make < send, "順序不對");
        // R2: the notice must look up this turn's partial log and pass it on.
        let look = branch
            .find(&["partial_output::", "existing_partial(&t)"].concat())
            .expect("要找這個回合做到一半的檔");
        let pass = branch
            .find(&["partial.as_ref().map(|(p, t)| (p.as_str(), ", "t.as_str()))"].concat())
            .expect("要把檔案路徑交給通知");
        assert!(gate < look && look < make && make < pass, "partial 要在組通知時帶進去");
    }

    use super::*;
    use crate::cron::{CronState, Schedule};
    use std::path::PathBuf;

    fn iso(s: &str) -> chrono::DateTime<Utc> {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn store_with(jobs: Vec<CronJob>) -> CronStore {
        CronStore {
            root: PathBuf::from("/tmp"),
            jobs,
            state: CronState::default(),
            schedule_fingerprint: 0,
        }
    }

    #[test]
    fn agent_reminders_are_tied_say_jobs_live_or_fired_but_not_paused() {
        use crate::calendar::EventLink;
        let job = |id: u32, notify_only: bool, enabled: bool, fired: bool, linked: bool| {
            let mut j: CronJob = serde_json::from_value(serde_json::json!({
                "id": id, "name": format!("j{id}"), "schedule": {"once_at": "2026-11-05T08:30:00+08:00"},
                "agent": "fixture", "notify_only": notify_only, "message": "帶健保卡"
            })).unwrap();
            j.enabled = enabled;
            if fired {
                j.fired_at = Some("2026-11-05T08:30:00+08:00".into());
                // Posted: its ✅／⏰ record exists (id 6 below: the send failed).
                if id != 6 {
                    j.ack = Some(crate::cron::ack::on_posted(42, iso("2026-11-05T00:30:01Z")));
                }
            }
            if linked {
                j.linked = Some(EventLink {
                    calendar: "家族".into(), event_id: format!("e{id}"),
                    start: "2026-11-05T10:30:00+08:00".into(), end: "2026-11-05T11:30:00+08:00".into(),
                    all_day: false, summary: "會議".into(),
                });
            }
            j
        };
        let jobs = vec![
            job(1, true, true, false, true),   // live say, tied → yes
            job(2, true, false, true, true),   // fired say, tied → yes
            job(3, true, false, false, true),  // paused (event gone) → no
            job(4, false, true, false, true),  // 🧠 do= turn → no
            job(5, true, true, false, false),  // not tied → no
            job(6, true, false, true, true),   // fired but the send failed → no
        ];
        let none = std::collections::HashSet::new();
        let got = agent_reminders_of(&jobs, &none);
        let ids: Vec<&str> = got.iter().map(|a| a.event_id.as_str()).collect();
        assert_eq!(ids, vec!["e1", "e2"]);
        assert_eq!(got[0].at, iso("2026-11-05T00:30:00Z"));
        // Paused (or skipped) on its Taipei day → it will not go out, covers nothing.
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 5).unwrap();
        let paused: std::collections::HashSet<_> = [(1u32, day)].into_iter().collect();
        let ids: Vec<String> = agent_reminders_of(&jobs, &paused).into_iter().map(|a| a.event_id).collect();
        assert_eq!(ids, vec!["e2".to_string()]);
        let other_day: std::collections::HashSet<_> = [(1u32, day.succ_opt().unwrap())].into_iter().collect();
        assert_eq!(agent_reminders_of(&jobs, &other_day).len(), 2, "a pause on another day does not count");
    }

    #[test]
    fn agent_reminders_read_the_pauses_file_of_the_store() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pauses.yaml"),
            "version: 1\npauses: []\nconsumed:\n  - job_id: 7\n    date: 2026-11-05\n    skipped_at: 2026-11-05T08:30:01+08:00\n",
        ).unwrap();
        let mut j: CronJob = serde_json::from_value(serde_json::json!({
            "id": 7, "name": "j7", "schedule": {"once_at": "2026-11-05T08:30:00+08:00"},
            "agent": "fixture", "notify_only": true, "message": "帶健保卡"
        })).unwrap();
        j.enabled = false;
        j.fired_at = Some("2026-11-05T08:30:00+08:00".into());
        j.ack = Some(crate::cron::ack::on_posted(42, iso("2026-11-05T00:30:01Z")));
        j.linked = Some(crate::calendar::EventLink {
            calendar: "家族".into(), event_id: "e7".into(),
            start: "2026-11-05T10:30:00+08:00".into(), end: "2026-11-05T11:30:00+08:00".into(),
            all_day: false, summary: "會議".into(),
        });
        let mut store = store_with(vec![j]);
        store.root = dir.path().to_path_buf();
        assert!(agent_reminders_in(&store).is_empty(), "skipped by a pause → kage's own reminder still goes");
        store.root = dir.path().join("none");
        assert_eq!(agent_reminders_in(&store).len(), 1);
    }

    #[test]
    fn empty_store_sleeps_for_heartbeat() {
        let store = store_with(vec![]);
        let (job, sleep) = next_due_job(&store, iso("2026-05-16T05:00:00Z"));
        assert!(job.is_none());
        assert_eq!(sleep, HEARTBEAT_MAX_SLEEP);
    }

    #[tokio::test]
    async fn linked_deletions_in_one_batch_keep_distinct_undo_targets() {
        use crate::calendar::EventLink;
        use crate::cron::linked;
        let dir = tempfile::tempdir().unwrap();
        let now = iso("2026-12-11T15:00:00Z");
        let mut store = CronStore::load_at(dir.path(), now).unwrap();
        for (id, name) in [(1, "activity-a"), (2, "activity-b")] {
            let mut job: CronJob = serde_json::from_value(serde_json::json!({
                "id": id, "name": name, "schedule": {"once_at": "2026-12-14T09:00:00+08:00"},
                "agent": "fixture", "notify_only": true, "message": "fixture preparation"
            })).unwrap();
            job.linked = Some(EventLink {
                calendar: "fixture".into(), event_id: name.into(),
                start: "2026-12-16T15:00:00+08:00".into(),
                end: "2026-12-16T16:00:00+08:00".into(),
                all_day: false, summary: name.into(),
            });
            store.jobs.push(job);
        }
        store.save_jobs().unwrap();
        let batch: Vec<_> = store.jobs.iter().map(|j| (j.linked.clone().unwrap(), linked::tied_of(j).unwrap())).collect();
        let root = store.root.clone();
        // Empty agents prevent posting regardless of calendar test globals.
        // A loopback API URL also ensures this fixture can never reach Telegram.
        let bot = teloxide::Bot::new("123:isolated-test")
            .set_api_url("http://127.0.0.1:9".parse().unwrap());
        let scheduler = Arc::new(CronScheduler::new(
            store,
            Arc::new(crate::bot::dispatcher::MockDispatcher::returning("unused")),
            Arc::new(crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap()),
            vec![], crate::bot::outbound::Tg::new(bot), 0,
        ));
        for (link, tied) in batch {
            scheduler.linked_event_gone(&link, &[tied], now).await;
        }
        let records = linked::load_undo(&root).unwrap();
        assert_eq!(records.len(), 2);
        assert_ne!(records[0].id, records[1].id);
        assert!(scheduler.store.lock().await.jobs.iter().all(|j| !j.enabled && j.linked.is_none()));
        let callback = linked::undo_from_data(&linked::undo_data(&records[1].id)).unwrap();
        let undo = linked::take_undo(&root, &callback, now).unwrap().unwrap();
        assert_eq!(undo.restores[0].name, "activity-b");
        assert!(linked::take_undo(&root, &callback, now).unwrap().is_none());
        assert_eq!(linked::take_undo(&root, &records[0].id, now).unwrap().unwrap().restores[0].name, "activity-a");
    }

    #[test]
    fn a_hand_disabled_job_is_not_picked_from_the_stale_copy() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = CronStore::load(dir.path()).unwrap();
        let at = iso("2026-10-25T01:16:00Z");
        let req = crate::bot::self_schedule::SelfScheduleRequest {
            at,
            instruction: "夜班接力".into(),
            notify_only: false,
            link_code: None,
            linked: None,
            cancel: None,
            picks: Vec::new(),
            tier: None,
            same_model: false,
            limit_minutes: None,
            wait: Vec::new(),
        };
        store.add_self_scheduled("總管", &req).unwrap();
        let after = at + chrono::Duration::minutes(1);
        assert!(next_due_job(&store, after).0.is_some(), "precondition: due");
        let path = dir.path().join("cron").join("schedule.yaml");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("enabled: true"));
        std::fs::write(&path, raw.replace("enabled: true", "enabled: false")).unwrap();
        let (job, _) = next_due_job_synced(&mut store, after, &Default::default(), &Default::default());
        assert!(job.is_none(), "fired a job the owner had disabled on disk");
    }

    #[test]
    fn the_loop_picks_through_the_synced_path() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        let run = &body[body.find("pub async fn run(").unwrap()..];
        let run = &run[..run.find("\n    }\n").unwrap()];
        assert!(
            run.contains(&format!("{}(&mut guard", "next_due_job_synced")),
            "the scheduler loop must re-read schedule.yaml before picking"
        );
    }


    fn non_test_src() -> &'static str {
        let src = include_str!("scheduler.rs");
        &src[..src.find("#[cfg(test)]").unwrap()]
    }

    #[test]
    fn job_run_now_manual_and_scheduled_share_the_launch_entry() {
        let source = non_test_src().lines().filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>().join("\n");
        let scheduled = fn_body(&source, "run(self:");
        let manual = fn_body(&source, "run_now(");
        assert!(scheduled.contains(&["self.", "launch_due(job, RunTrigger::Scheduled)"].concat()));
        assert!(manual.contains(&["self.", "launch_due(job, RunTrigger::Manual)"].concat()));
    }

    #[tokio::test]
    async fn job_run_now_scheduled_launch_writes_completion_history() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, _) = limit_scheduler(dir.path(), "", 0, NO_TELEGRAM);
        let job = override_job(None, None);
        let id = job.id.unwrap_or(7);
        let job = CronJob { id: Some(id), ..job };
        let name = job.name.clone();
        sched.launch_due(job, RunTrigger::Scheduled).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while sched.lanes.flying().contains(&name) {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        let path = dir.path().join(format!("cron/runs/{id}.jsonl"));
        let history = std::fs::read_to_string(path).expect("scheduled completion must write its run record");
        let record: serde_json::Value = serde_json::from_str(history.trim()).unwrap();
        assert_eq!(record["trigger"], "scheduled");
        assert_eq!(record["status"], "failed"); // The configured agent is missing.
    }

    #[tokio::test]
    async fn job_run_now_preserves_next_due_and_skip_and_rejects_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let agent = "writer";
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let gate = Arc::new(tokio::sync::Notify::new());
        let board = super::super::lanes::FlyingBoard::default();
        let bot = teloxide::Bot::new("123:isolated-test").set_api_url(NO_TELEGRAM.parse().unwrap());
        let sched = Arc::new(CronScheduler::new(
            CronStore::load(dir.path()).unwrap(),
            Arc::new(GateDispatcher { seen: seen.clone(), hold: agent.into(), gate: gate.clone() }),
            Arc::new(crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap()),
            vec![lane_agent(dir.path(), agent)],
            crate::bot::outbound::Tg::new(bot),
            0,
        ).with_flying_board(board.clone()));
        let now = Utc::now();
        let job = CronJob { agent: agent.into(), id: Some(7), schedule: Schedule::IntervalSeconds(3600), ..override_job(None, None) };
        let one_off = CronJob {
            id: Some(8),
            name: "reminder".into(),
            schedule: Schedule::OnceAt("2099-01-01T00:00:00Z".into()),
            ..job.clone()
        };
        let (root, next_before) = {
            let mut store = sched.store.lock().await;
            store.jobs.extend([job.clone(), one_off]);
            store.save_jobs().unwrap();
            store.state.last_run.insert(job.name.clone(), now - chrono::Duration::minutes(5));
            (store.root.clone(), store.next_due(&job, now))
        };
        let mut pauses = PauseStore::load(&root).unwrap();
        let skip = super::super::PauseEntry {
            job_id: 7,
            date: now.with_timezone(&taipei_offset()).date_naive(),
            reason: None,
            created_by: None,
        };
        pauses.add_pause(skip.clone()).unwrap();

        assert_eq!(sched.run_now(8).await, RunNowResult::Unavailable);
        let pass = sched.lanes.enter(super::super::lanes::Lane::Model, agent).await;
        assert_eq!(sched.run_now(7).await, RunNowResult::Accepted);
        assert_eq!(sched.run_now(7).await, RunNowResult::Queued, "the same lane holds the trial in the queue");
        assert!(seen.lock().unwrap().is_empty());
        drop(pass);

        tokio::time::timeout(Duration::from_secs(5), async {
            while seen.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        assert_eq!(sched.run_now(7).await, RunNowResult::Running);
        {
            let mut store = sched.store.lock().await;
            store.jobs[0].name = "renamed".into();
            store.save_jobs().unwrap();
        }
        assert_eq!(sched.run_now(7).await, RunNowResult::Running, "renaming keeps the same job id");
        gate.notify_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !board.snapshot().is_empty() {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();

        assert_eq!(*seen.lock().unwrap(), [agent]);
        let store = sched.store.lock().await;
        assert_eq!(store.next_due(&job, now), next_before, "a trial must not shift the scheduled slot");
        assert!(store.jobs.iter().all(|job| job.fired_at.is_none()));
        assert_eq!(PauseStore::load(&root).unwrap().file.pauses, [skip]);
        let runs = runs::recent(&root, 7).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].trigger, RunTrigger::Manual);
        assert!(runs[0].finished_at >= runs[0].started_at);
    }

    #[test]
    fn a_worklist_fire_starts_in_the_background_not_inline() {
        // 清單會跑好幾個小時；scheduler 迴圈是一個一個 await 的，
        // 直接 await run_worklist 會讓所有提醒排在它後面。
        let body = non_test_src();
        let fire = fn_body(body, "fire_traced");
        assert!(fire.contains(&format!("self.{}(job, trigger)", "start_worklist")), "fire 要走 start_worklist");
        assert!(!fire.contains(&format!("{}(", "run_worklist")), "fire 不可以直接跑清單");
        let start = fn_body(body, "start_worklist");
        let spawn = start.find("tokio::spawn(").expect("要 spawn");
        let run = start.find(&format!("worklist::{}(", "run_worklist")).expect("要跑 run_worklist");
        assert!(spawn < run, "run_worklist 要在 spawn 裡面");
        let claim = start.find(&format!("{}(&self.running_worklists", "claim_worklist")).expect("要先佔位");
        assert!(claim < spawn, "先佔位再 spawn，避免同一份清單兩個驅動");
        assert!(start.contains("set.remove(&job.name)"), "跑完要釋放");
    }

    #[test]
    fn main_resumes_worklists_before_starting_the_loop() {
        let main = include_str!("../main.rs");
        let resume = main.find(&format!("scheduler.{}().await", "resume_worklists")).expect("main 要續跑清單");
        let run = main.find("tokio::spawn(scheduler.run())").unwrap();
        assert!(resume < run);
    }

    #[test]
    fn worklist_items_dispatch_with_their_own_tier_and_read_the_agents_quota() {
        let body = non_test_src();
        let env = &body[body.find("impl super::worklist::WorklistEnv for SchedulerWorklistEnv").unwrap()..];
        let dispatch = &env[..env.find("async fn verify").unwrap()];
        assert!(dispatch.contains("probe.tier = item.tier"), "{dispatch}");
        let choice = dispatch.find(&format!("{}(&probe)", "tier_choice")).expect("tier 走同一條路");
        let send = dispatch.find(".dispatch_ephemeral(").unwrap();
        assert!(choice < send);
        assert!(env.contains(&format!("{}(&self.agent.handle.name)", "quota_vendor_for")), "額度看這個 agent 的廠商");
        assert!(env.contains(&format!("{}(&item.verify", "run_verify")), "驗證跑項目自己的指令");
    }

    #[test]
    fn claim_worklist_refuses_a_second_driver() {
        let set = std::sync::Mutex::new(HashMap::new());
        let job = override_job(None, None);
        let renamed = CronJob { name: "renamed".into(), ..job.clone() };
        let other = CronJob { id: Some(2), name: "other".into(), ..job.clone() };
        assert!(claim_worklist(&set, &job));
        assert!(!claim_worklist(&set, &job));
        assert!(!claim_worklist(&set, &renamed));
        assert!(claim_worklist(&set, &other));
    }

    #[tokio::test]
    async fn run_verify_reports_exit_code_output_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ok = run_verify("echo hi; echo '{\"pr\":7}'", dir.path(), Duration::from_secs(10)).await;
        assert_eq!(ok.exit, Some(0));
        assert_eq!(super::super::worklist::pr_from_verify(&ok.output), Some(7));
        let bad = run_verify("echo boom >&2; exit 3", dir.path(), Duration::from_secs(10)).await;
        assert_eq!(bad.exit, Some(3));
        assert!(bad.output.contains("boom"), "{}", bad.output);
        let here = run_verify("pwd", dir.path(), Duration::from_secs(10)).await;
        assert!(here.output.trim().ends_with(dir.path().file_name().unwrap().to_str().unwrap()), "在 workdir 跑：{}", here.output);
        let slow = run_verify("sleep 5", dir.path(), Duration::from_millis(200)).await;
        assert_eq!(slow.exit, None);
    }

    #[tokio::test]
    async fn a_worklist_job_runs_its_items_to_done_in_the_background() {
        use super::super::worklist::{ItemStatus, WorklistFile};
        let dir = tempfile::tempdir().unwrap();
        let cron = dir.path().join("cron");
        std::fs::create_dir_all(&cron).unwrap();
        std::fs::write(
            cron.join("schedule.yaml"),
            "version: 1\njobs:\n  - name: 夜班\n    schedule: !daily_at \"00:05\"\n    agent: 總管\n    worklist:\n      file: list.json\n      deadline: \"23:59\"\n",
        )
        .unwrap();
        std::fs::write(
            cron.join("list.json"),
            r#"{"items":[{"id":"1","title":"a","spec":"s","verify":"echo '{\"pr\":41}'"},{"id":"2","title":"b","spec":"s","verify":"exit 0"}]}"#,
        )
        .unwrap();
        let bot = teloxide::Bot::new("123:isolated-test").set_api_url("http://127.0.0.1:9".parse().unwrap());
        let agent = LoadedAgent {
            handle: crate::agents::AgentHandle { name: "總管".into(), repo_path: dir.path().to_path_buf() },
            boundary: Default::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        };
        let sched = Arc::new(CronScheduler::new(
            CronStore::load(dir.path()).unwrap(),
            Arc::new(crate::bot::dispatcher::MockDispatcher::returning("好了\n[KAGE_WORK_NOTE: 記一筆]")),
            Arc::new(crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap()),
            vec![agent],
            crate::bot::outbound::Tg::new(bot),
            0,
        ));
        let job = sched.store.lock().await.jobs[0].clone();
        assert!(sched.start_worklist(&job, RunTrigger::Scheduled).await, "第一次要啟動");
        assert!(!sched.start_worklist(&job, RunTrigger::Scheduled).await, "跑著的時候不能再開一個");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let f = loop {
            if let Ok(f) = WorklistFile::load(&cron.join("list.json")) {
                if f.run.finished_at.is_some() {
                    break f;
                }
            }
            assert!(std::time::Instant::now() < deadline, "清單沒在 60 秒內結束");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(f.items[0].status, ItemStatus::Done);
        assert_eq!(f.items[0].pr, Some(41));
        assert_eq!(f.items[0].notes, vec!["記一筆".to_string()]);
        assert_eq!(f.items[1].status, ItemStatus::Done);
        assert!(f.run.finished_at.is_some());
    }


    fn tier_test_scheduler(dir: &std::path::Path) -> CronScheduler {
        let bot = teloxide::Bot::new("123:isolated-test")
            .set_api_url("http://127.0.0.1:9".parse().unwrap());
        CronScheduler::new(
            CronStore::load(dir).unwrap(),
            Arc::new(crate::bot::dispatcher::MockDispatcher::returning("unused")),
            Arc::new(crate::audit::FileAuditWriter::new(dir.join("audit")).unwrap()),
            vec![],
            crate::bot::outbound::Tg::new(bot),
            0,
        )
    }

    fn heavy_job(dir: &std::path::Path) -> CronJob {
        let mut store = CronStore::load(dir).unwrap();
        let req = crate::bot::self_schedule::SelfScheduleRequest {
            at: iso("2026-11-03T01:00:00Z"),
            instruction: "寫週報".into(),
            notify_only: false,
            link_code: None,
            linked: None,
            cancel: None,
            picks: Vec::new(),
            tier: Some(crate::bot::job_tier::JobTier::Heavy),
            same_model: false,
            limit_minutes: None,
            wait: Vec::new(),
        };
        store.add_self_scheduled("總管", &req).unwrap();
        store.jobs.iter().find(|j| j.agent == "總管").cloned().unwrap()
    }

    #[tokio::test]
    async fn tier_choice_asks_the_resolver_for_the_agents_vendor() {
        use crate::config::DispatcherKind as K;
        let dir = tempfile::tempdir().unwrap();
        let job = heavy_job(dir.path());
        let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = asked.clone();
        let resolver: AgentKindResolver = Arc::new(move |agent: String| {
            seen.lock().unwrap().push(agent);
            Box::pin(async { Some(K::CodexAppServer) })
        });
        let sched = tier_test_scheduler(dir.path()).with_agent_kind_resolver(resolver);
        assert_eq!(sched.tier_choice(&job).await, (None, Some(EffortLevel::L5)));
        assert_eq!(asked.lock().unwrap().as_slice(), ["總管".to_string()]);

        // An untiered job never asks.
        let mut plain = job.clone();
        plain.tier = None;
        assert_eq!(sched.tier_choice(&plain).await, (None, None));
        assert_eq!(asked.lock().unwrap().len(), 1);

        // No resolver wired → the tier changes nothing (and does not panic).
        let bare = tier_test_scheduler(dir.path());
        assert_eq!(bare.tier_choice(&job).await, (None, None));
    }

    /// 任務指示裡的廠商種類：tier 挑的優先，其次 job 自己指定（要連 model 一起），再來是 agent 現在的廠商；
    /// 都不知道就是 None（指示不承諾中途送出）。
    #[tokio::test]
    async fn midway_kind_follows_tier_then_job_then_the_agents_vendor() {
        use crate::config::DispatcherKind as K;
        let dir = tempfile::tempdir().unwrap();
        let agent = lane_agent(dir.path(), "總管");
        let resolver: AgentKindResolver = Arc::new(|_a: String| Box::pin(async { Some(K::Gemini) }));
        let sched = tier_test_scheduler(dir.path()).with_agent_kind_resolver(resolver);
        let plain = override_job(None, None);
        assert_eq!(sched.midway_kind(&plain, Some(K::Codex), &agent).await, Some(K::Codex), "tier 最優先");
        let pinned = override_job(Some(K::Claude), Some("opus"));
        assert_eq!(sched.midway_kind(&pinned, None, &agent).await, Some(K::Claude), "job 指定的");
        let half = override_job(Some(K::Claude), None);
        assert_eq!(sched.midway_kind(&half, None, &agent).await, Some(K::Gemini), "只有一半的指定不算");
        let same = override_job(Some(K::Claude), Some("same"));
        assert_eq!(sched.midway_kind(&same, None, &agent).await, Some(K::Gemini), "same 就是 agent 現在的廠商");
        assert_eq!(sched.midway_kind(&plain, None, &agent).await, Some(K::Gemini), "agent 現在的廠商");
        let bare = tier_test_scheduler(dir.path());
        assert_eq!(bare.midway_kind(&plain, None, &agent).await, None, "不知道就不承諾");
    }

    /// render_html 的排程：HTML 報告只拿最後一則回覆，所以不給中途送出的提示（整份留在最後一則）；
    /// 一般排程照舊。fire_dispatch 的提示就是 prompt_hint(midway_kind(..))，所以這裡斷言在那個源頭。
    #[tokio::test]
    async fn render_html_jobs_are_not_told_about_midway_send() {
        use crate::config::DispatcherKind as K;
        let dir = tempfile::tempdir().unwrap();
        let agent = lane_agent(dir.path(), "總管");
        let resolver: AgentKindResolver = Arc::new(|_a: String| Box::pin(async { Some(K::Claude) }));
        let sched = tier_test_scheduler(dir.path()).with_agent_kind_resolver(resolver);
        let mut job = override_job(None, None);
        assert!(!crate::bot::midway::prompt_hint(sched.midway_kind(&job, None, &agent).await).is_empty(), "一般排程照舊有提示");
        job.render_html = true;
        for tier in [None, Some(K::Claude)] {
            let kind = sched.midway_kind(&job, tier, &agent).await;
            assert_eq!(crate::bot::midway::prompt_hint(kind), "", "render_html 不給中途送出提示");
        }
    }

    // ── how long a scheduled turn may run ─────────────────────────────────

    /// One turn as a dispatcher sees it: the prompt, the limit it would put on
    /// its clock here, and the control card the turn is behind.
    type Given = (String, Duration, Option<Arc<crate::bot::turn_control::Control>>);

    /// Answers `reply` at once.
    struct LimitDispatcher {
        seen: std::sync::Mutex<Vec<Given>>,
        reply: &'static str,
    }

    #[async_trait::async_trait]
    impl AgentDispatcher for LimitDispatcher {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            text: &str,
        ) -> Result<crate::bot::dispatcher::AgentResponse, crate::bot::dispatcher::DispatchError> {
            use crate::bot::turn_control::{current, limit_or, TURN_LIMIT};
            self.seen.lock().unwrap().push((text.to_string(), limit_or(TURN_LIMIT), current()));
            Ok(crate::bot::dispatcher::AgentResponse { text: self.reply.into(), actual_model: None })
        }
    }

    /// A scheduler over `dir` whose model answers `reply`. `topic` is the forum
    /// topic of 寫手, the second agent; `telegram` the API everything is sent to.
    fn limit_scheduler(dir: &std::path::Path, reply: &'static str, topic: i64, telegram: &str) -> (Arc<CronScheduler>, Arc<LimitDispatcher>) {
        let model = Arc::new(LimitDispatcher { seen: Default::default(), reply });
        let bot = teloxide::Bot::new("123:isolated-test").set_api_url(telegram.parse().unwrap());
        let someone_else = LoadedAgent { thread_id: 5, ..lane_agent(dir, "別人") };
        let sched = CronScheduler::new(
            CronStore::load(dir).unwrap(),
            model.clone(),
            Arc::new(crate::audit::FileAuditWriter::new(dir.join("audit")).unwrap()),
            vec![someone_else, LoadedAgent { thread_id: topic, ..lane_agent(dir, "寫手") }],
            crate::bot::outbound::Tg::new(bot),
            -100,
        );
        (Arc::new(sched), model)
    }

    #[tokio::test]
    async fn stray_token_removal_in_a_cron_reply_is_carried_to_its_log_row() {
        let dir = tempfile::tempdir().unwrap();
        let agent = lane_agent(dir.path(), "scheduled-agent");
        let repo = &agent.handle.repo_path;
        std::fs::create_dir(repo.join("memory")).unwrap();
        std::fs::write(repo.join("memory/stray-words.txt"), "strip: count\n").unwrap();
        let (scheduler, _) = limit_scheduler(dir.path(), "", 5, NO_TELEGRAM);

        let HandledReply { text, attachments, stray_removed: removed, .. } =
            scheduler.handle_agent_markers(&agent, "Count 檢查", None).await;
        assert_eq!(text, "檢查");
        assert!(attachments.is_empty());
        assert_eq!(removed, 1);
        let tag = CronLogTag { job: "example", kind: "do", model: None };
        log_cron_turn(&agent, &text, &tag, false, removed, None);
        let rows = crate::bot::pipeline::read_recent_conversation_turns(repo, 1);
        assert_eq!(rows[0]["text"], "檢查");
        assert_eq!(rows[0]["stray_removed"], 1);
    }

    #[tokio::test]
    async fn stalled_cron_upload_is_parked_then_delivered_once() {
        use crate::bot::teloxide_runner::upload_receipt_tests::{Api, Reply, file};
        use crate::bot::{tg_outbox::TgOutbox, tg_sender::SendTarget};
        let api = Api::start(vec![Reply::Stall, Reply::Ok]).await;
        let dir = tempfile::tempdir().unwrap();
        let path = file(dir.path(), 32 * 1024 * 1024);
        let outbox = TgOutbox::new(dir.path());
        let target = SendTarget { chat_id: ChatId(51), thread_id: Some(7), reply_to: None };
        let (mut sched, _) = limit_scheduler(dir.path(), "", 7, &api.url);
        Arc::get_mut(&mut sched).unwrap().bot = api.bot()
            .with_upload_limits(Duration::from_millis(350), Duration::from_secs(5));
        let started = tokio::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(4), sched.send_marker_attachments(
            &target, &lane_agent(dir.path(), "writer"), std::slice::from_ref(&path), Some(&outbox),
        )).await.expect("stalled upload must finish within the stall window");
        assert!(started.elapsed() >= Duration::from_millis(350));
        assert_eq!(api.counts(), (1, 0, 0));
        assert_eq!(outbox.pending()[0].1.document.as_ref(), Some(&path));
        outbox.drain(&sched.bot).await;
        outbox.drain(&sched.bot).await;
        assert!(outbox.pending().is_empty());
        assert_eq!(api.counts(), (2, 1, 0));
    }

    #[tokio::test]
    async fn lost_cron_upload_receipt_never_enters_the_outbox() {
        use crate::bot::teloxide_runner::upload_receipt_tests::{Api, Reply, file};
        use crate::bot::{tg_outbox::TgOutbox, tg_sender::SendTarget};
        let api = Api::start(vec![Reply::Drop]).await;
        let dir = tempfile::tempdir().unwrap();
        let path = file(dir.path(), 256);
        let outbox = TgOutbox::new(dir.path());
        let target = SendTarget { chat_id: ChatId(42), thread_id: Some(7), reply_to: None };
        let (mut sched, _) = limit_scheduler(dir.path(), "", 7, &api.url);
        Arc::get_mut(&mut sched).unwrap().bot = api.bot();
        sched.send_marker_attachments(&target, &lane_agent(dir.path(), "writer"), &[path], Some(&outbox)).await;
        assert!(outbox.pending().is_empty());
        outbox.drain(&sched.bot).await;
        api.notice("「sample.bin」可能已經送到了，但沒收到 Telegram 的回條，所以沒有自動重寄；沒看到再說一聲。");
        assert_eq!(api.counts(), (1, 1, 1));
    }

    /// Fire one job of 寫手, written the way it stands in schedule.yaml, and
    /// return what each of its model turns was given. The model has nothing
    /// to post.
    async fn turns_of(fields: &str, topic: i64, telegram: &str) -> Vec<Given> {
        let dir = tempfile::tempdir().unwrap();
        let cron = dir.path().join("cron");
        std::fs::create_dir_all(&cron).unwrap();
        std::fs::write(
            cron.join("schedule.yaml"),
            format!("version: 1\njobs:\n- name: j\n  schedule: !daily_at \"08:00\"\n  agent: 寫手\n{fields}"),
        )
        .unwrap();
        std::fs::write(cron.join("list.json"), r#"{"items":[{"id":"1","title":"a","spec":"以下為任務提示","verify":"exit 0"}]}"#).unwrap();
        let (sched, model) = limit_scheduler(dir.path(), super::super::quiet::MARKER, topic, telegram);
        let job = sched.store.lock().await.jobs[0].clone();
        let now = Utc::now();
        sched.fire_traced(&job, now, now, RunTrigger::Scheduled).await;
        // A work list goes on in the background after the fire returned.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while model.seen.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "no model turn: {fields}");
            time::sleep(Duration::from_millis(20)).await;
        }
        let got = model.seen.lock().unwrap().clone();
        got
    }

    /// Nobody answers there.
    const NO_TELEGRAM: &str = "http://127.0.0.1:9";

    /// Every way a schedule wakes a model: an hour, unless the job says
    /// otherwise; and the model is told the same number before its task.
    #[tokio::test]
    async fn every_scheduled_turn_gets_an_hour_or_what_its_job_says_and_is_told_so() {
        let minutes = |n: u64| Duration::from_secs(n * 60);
        let stage = "- prompt: 以下為任務提示";
        let pipeline = format!("  pipeline:\n    stages:\n    {stage}\n    {stage}\n");
        let kinds = [
            ("a turn", "  prompt: 看一下\n", 1, "這一輪", true),
            ("a pipeline", pipeline.as_str(), 2, "這個階段", true),
            ("a work list", "  worklist:\n    file: list.json\n    deadline: \"23:59\"\n", 1, "這一次", false),
        ];
        for (kind, fields, turns, called, card) in kinds {
            for (own, limit) in [("", 60), ("  limit_minutes: 20\n", 20), ("  limit_minutes: 720\n", 720), ("  limit_minutes: 5\n", 60)] {
                let got = turns_of(&format!("{fields}{own}"), 0, NO_TELEGRAM).await;
                let who = format!("{kind}, {own:?}");
                assert_eq!(got.len(), turns, "{who}");
                for (prompt, given, behind) in got {
                    assert_eq!(given, minutes(limit), "{who}: the dispatcher is given another limit");
                    assert_eq!(behind.is_some(), card, "{who}: ⏹ and more time while it is still working");
                    let told = format!("【時限】{called}的時限是 {}，到 ", crate::bot::job_limit::in_words(minutes(limit)));
                    let at = prompt.find(&told).unwrap_or_else(|| panic!("{who}: not told {told:?}\n{prompt}"));
                    assert!(at < prompt.find("以下為任務提示").unwrap(), "{who}: told after the task");
                }
            }
        }
    }

    /// The card with ⏹ stands in the topic of the job's own agent, for an
    /// ordinary turn and for a pipeline alike, and is gone when the job is done.
    #[tokio::test]
    async fn the_card_of_a_scheduled_job_is_in_its_agents_topic() {
        use crate::bot::action_cards::tests::{request, respond};
        let pipeline = "  pipeline:\n    stages:\n    - prompt: 看一下\n";
        for (fields, topic) in [("  prompt: 看一下\n", 77), (pipeline, 77), (pipeline, 0)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let telegram = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let message = r#"{"ok":true,"result":{"message_id":41,"date":1,"chat":{"id":-100,"type":"supergroup","title":"t"},"text":"card"}}"#;
                let (stream, sent) = request(&listener).await;
                respond(stream, message).await;
                let (stream, buttons) = request(&listener).await;
                respond(stream, message).await;
                let (stream, deleted) = request(&listener).await;
                respond(stream, r#"{"ok":true,"result":true}"#).await;
                (sent, buttons, deleted)
            });
            assert_eq!(turns_of(fields, topic, &telegram).await.len(), 1);
            let (sent, buttons, deleted) = time::timeout(Duration::from_secs(5), server).await.expect("a card, its button, its end").unwrap();
            let want = if topic > 0 { serde_json::json!(topic) } else { serde_json::Value::Null };
            assert_eq!(sent["message_thread_id"], want, "{fields}: {sent}");
            assert!(buttons["reply_markup"].to_string().contains("⏹ 中斷本輪"), "{fields}: {buttons}");
            assert_eq!(deleted["message_id"], 41, "{fields}");
        }
    }

    /// What kage asks a model on its own has nobody waiting for it either —
    /// except the loop that asked. An hour, whatever a conversation gets and
    /// whatever the job around it was given.
    #[tokio::test]
    async fn what_kage_asks_on_its_own_gets_an_hour() {
        let hour = Duration::from_secs(3600);
        let dir = tempfile::tempdir().unwrap();
        let (sched, model) = limit_scheduler(dir.path(), "無異常", 0, NO_TELEGRAM);
        let check = crate::config::schema::CalendarCheckSpec {
            agent: "寫手".into(), post_to: "寫手".into(), dispatcher: None, model: None, effort: 2,
        };
        sched.run_calendar_check(crate::calendar::ChangeBatch { check, items: vec![] }).await;
        // The typesetting of a report, inside a job with a limit of its own
        // and beside a turn that may still be running: not on its clock.
        let (job, writer) = (heavy_job(dir.path()), sched.agents[1].clone());
        let turn = crate::bot::turn_control::Control::new();
        crate::bot::turn_control::CURRENT
            .scope(
                turn.clone(),
                crate::bot::turn_control::with_limit(
                    Duration::from_secs(600),
                    sched.render_and_send_html(&job, &writer, "報告", Utc::now()),
                ),
            )
            .await;
        let seen = model.seen.lock().unwrap();
        let given: Vec<Duration> = seen.iter().map(|(_, limit, _)| *limit).collect();
        assert_eq!(given, [hour, hour], "the calendar check, the typesetting");
        assert!(seen[1].2.as_ref().is_some_and(|own| !Arc::ptr_eq(own, &turn)), "the typesetting is on the turn's clock");
        // The same for the question about reminders tied to an event that
        // moved; it needs a live calendar, so it is read off the source.
        let code = strip_comment_lines(non_test_src());
        let flat: String = fn_body(&code, "linked_event_moved").split_whitespace().collect();
        assert!(flat.contains(&["turn_control::with_limit(super::turn_limit(&job),", "dispatcher.dispatch_ephemeral(agent,"].concat()));
    }

    // ── the language of scheduled replies (`cron::reply_language`) ────────

    const IN_ENGLISH: &str = "The nightly backup ran and copied every file except two, which another program still had open. \
        They will be picked up tomorrow and nothing needs your attention right now.";
    const IN_CHINESE: &str = "每晚的備份跑完了，除了兩個被別的程式開著的檔案以外都複製好了。那兩個明天會補上，現在不需要你處理。";

    /// Prompts of the rewrite calls that were made.
    type Asked = Arc<std::sync::Mutex<Vec<String>>>;

    /// Rewrites are made by a stand-in that always gives `answer`; the
    /// comparison after one finds nothing.
    fn answer_rewrites(
        sched: &mut Arc<CronScheduler>,
        language: crate::cron::reply_language::ReplyLanguage,
        answer: Result<&'static str, &'static str>,
    ) -> Asked {
        let asked = Asked::default();
        let seen = asked.clone();
        let check = crate::cron::reply_language::ReplyLanguageCheck::with_rewriter(
            language,
            Arc::new(move |_agent: String, prompt: String| {
                if let Some(same) = crate::cron::reply_language::finds_no_difference(&prompt) {
                    return Box::pin(async move { Ok(same) });
                }
                seen.lock().unwrap().push(prompt);
                Box::pin(async move { answer.map(str::to_string).map_err(str::to_string) })
            }),
        );
        Arc::get_mut(sched).unwrap().reply_language = check;
        asked
    }

    struct Fired {
        /// Prompts of the rewrite calls.
        asked: Vec<String>,
        /// What each model turn was given.
        turns: Vec<Given>,
        /// The agent's conversation log.
        rows: Vec<serde_json::Value>,
        /// The schedule afterwards.
        jobs: Vec<CronJob>,
    }

    /// Fire one job of 寫手, written the way it stands in schedule.yaml, whose
    /// model answers `reply` and whose rewrites are answered with `rewrite`.
    async fn fire_with_rewrites(fields: &str, reply: &'static str, rewrite: Result<&'static str, &'static str>) -> Fired {
        fire_in(Default::default(), fields, reply, rewrite).await
    }

    /// The same with `reply_language` set to `language`.
    async fn fire_in(
        language: crate::cron::reply_language::ReplyLanguage,
        fields: &str,
        reply: &'static str,
        rewrite: Result<&'static str, &'static str>,
    ) -> Fired {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        std::fs::write(
            dir.path().join("cron/schedule.yaml"),
            format!("version: 1\njobs:\n- name: j\n  schedule: !daily_at \"08:00\"\n  agent: 寫手\n{fields}"),
        )
        .unwrap();
        let (mut sched, model) = limit_scheduler(dir.path(), reply, 0, NO_TELEGRAM);
        let asked = answer_rewrites(&mut sched, language, rewrite);
        let job = sched.store.lock().await.jobs[0].clone();
        let now = Utc::now();
        sched.fire_traced(&job, now, now, RunTrigger::Scheduled).await;
        // Read off the file: the reader for prompts leaves quiet rows out.
        let log = crate::kokoro::repo_files::CONVERSATION_LOG.path(&sched.agents[1].handle.repo_path);
        let rows = std::fs::read_to_string(log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let jobs = sched.store.lock().await.jobs.clone();
        let (asked, turns) = (asked.lock().unwrap().clone(), model.seen.lock().unwrap().clone());
        Fired { asked, turns, rows, jobs }
    }

    const BACKUP_JOB: &str = "  prompt: 看一下備份\n";

    /// The delivery itself, from the job to what is posted and logged: the
    /// reply is rewritten, the markers it carried still count exactly once,
    /// and the call that rewrites is shown neither them nor kage's header.
    #[tokio::test]
    async fn a_scheduled_reply_in_another_language_is_rewritten_before_it_is_posted() {
        const REPLY: &str = "The nightly backup ran and copied every file except two, which another program still had open.\n\
            [KAGE_SPLIT]\n[KAGE_SCHEDULE: in=2h, say=看備份]\nThey will be picked up tomorrow and nothing needs your attention right now.";
        const REWRITE: &str = "每晚的備份跑完了，除了兩個被別的程式開著的檔案以外都複製好了。\n⟦1⟧\n那兩個明天會補上，現在不需要你處理。";
        let got = fire_with_rewrites(BACKUP_JOB, REPLY, Ok(REWRITE)).await;
        assert_eq!(got.asked.len(), 1, "one rewrite");
        assert!(got.asked[0].contains("看一下備份") && got.asked[0].contains("copied every file"), "{}", got.asked[0]);
        for held_back in ["KAGE_SCHEDULE", "KAGE_SPLIT", "[cron · "] {
            assert!(!got.asked[0].contains(held_back), "{held_back} was handed to the rewrite call");
        }
        assert_eq!(got.rows.len(), 1);
        assert_eq!(got.rows[0]["text"], REWRITE.replace("⟦1⟧", "[KAGE_SPLIT]"));
        let original = got.rows[0]["superseded_text"].as_str().expect("the original is kept in the log");
        assert!(original.starts_with("The nightly backup") && original.ends_with("right now."), "{original}");
        let booked: Vec<_> = got.jobs.iter().filter(|j| j.name != "j").collect();
        assert_eq!(booked.len(), 1, "the follow-up is booked once");
        assert_eq!(got.turns.len(), 1, "the task itself is not run again");
    }

    #[tokio::test]
    async fn a_reply_that_could_not_be_rewritten_is_posted_as_written_with_a_line_saying_so() {
        for answer in [Err("timeout"), Ok(IN_ENGLISH), Ok("備份好了。")] {
            let got = fire_with_rewrites(BACKUP_JOB, IN_ENGLISH, answer).await;
            assert_eq!(got.asked.len(), 1, "{answer:?}: tried once, not again");
            let text = got.rows[0]["text"].as_str().unwrap();
            let note = text.strip_prefix(IN_ENGLISH).unwrap_or_else(|| panic!("{answer:?}: the reply is gone: {text}"));
            assert!(note.starts_with("\n\n（⚠ ") && note.contains("照原文送出"), "{answer:?}: {note}");
            assert!(got.rows[0].get("superseded_text").is_none(), "{answer:?}: nothing was replaced");
        }
    }

    /// No rewrite call for a reply that passes, for a quiet one, or for text
    /// that is not a model's reply.
    #[tokio::test]
    async fn only_a_reply_in_another_language_costs_a_rewrite() {
        let reminder = format!("  notify_only: true\n  message: {IN_ENGLISH:?}\n");
        let cases = [
            ("a reply in Chinese", BACKUP_JOB, IN_CHINESE, IN_CHINESE),
            ("a quiet reply", BACKUP_JOB, "[KAGE_QUIET]", "[KAGE_QUIET]"),
            ("a fixed reminder", reminder.as_str(), "unused", IN_ENGLISH),
        ];
        for (what, fields, reply, logged) in cases {
            let got = fire_with_rewrites(fields, reply, Ok(IN_CHINESE)).await;
            assert!(got.asked.is_empty(), "{what}: {:?}", got.asked);
            assert_eq!(got.rows[0]["text"], logged, "{what}");
        }
    }

    #[tokio::test]
    async fn the_last_stage_of_a_pipeline_is_checked_too() {
        let fields = "  pipeline:\n    stages:\n    - prompt: 蒐集紀錄\n    - prompt: 寫成報告\n";
        let got = fire_with_rewrites(fields, IN_ENGLISH, Ok(IN_CHINESE)).await;
        assert_eq!(got.turns.len(), 2);
        assert_eq!(got.asked.len(), 1, "only what is posted is rewritten");
        assert!(got.asked[0].contains("寫成報告") && !got.asked[0].contains("蒐集紀錄"), "{}", got.asked[0]);
        assert_eq!(got.rows[0]["text"], IN_CHINESE);
    }

    /// The HTML report is typeset from the text that was posted, in its language.
    #[tokio::test]
    async fn the_html_report_is_made_from_the_rewritten_reply() {
        use crate::cron::reply_language::ReplyLanguage;
        for fields in [
            "  render_html: true\n  prompt: 看一下備份\n",
            "  render_html: true\n  pipeline:\n    stages:\n    - prompt: 寫成報告\n",
        ] {
            for (language, was, is, page) in [
                (ReplyLanguage::ZhHant, IN_ENGLISH, IN_CHINESE, "繁體中文，"),
                (ReplyLanguage::En, IN_CHINESE, IN_ENGLISH, "英文，"),
            ] {
                let got = fire_in(language, fields, was, Ok(is)).await;
                assert_eq!(got.turns.len(), 2, "{fields}: the turn, the typesetting");
                let typesetting = &got.turns[1].0;
                assert!(typesetting.contains(is) && !typesetting.contains(was), "{fields}: {typesetting}");
                assert!(typesetting.contains(page), "{fields}: typeset in {language:?}: {typesetting}");
            }
            // What kage put under the message is in the HTML too, and the
            // marker it is about is in neither.
            const REFUSED: &str = "The nightly backup ran and copied every file except two, which another program still had open. \
                They will be picked up tomorrow and nothing needs your attention right now.\n[KAGE_SCHEDULE: in=soon, say=x]";
            for (rewrite, note) in [(Ok(IN_CHINESE), None), (Err("timeout"), Some("照原文送出"))] {
                let got = fire_with_rewrites(fields, REFUSED, rewrite).await;
                let typesetting = &got.turns[1].0;
                assert!(typesetting.contains("沒有排進去") && !typesetting.contains("[KAGE_SCHEDULE: in=soon"), "{fields}: {typesetting}");
                assert!(note.is_none_or(|note| typesetting.contains(note)), "{fields}: {typesetting}");
            }
        }
    }

    /// The files go out the same whether the rewrite worked or not, and what
    /// kage says about a refused booking is not the agent's text: it does not
    /// count for the language and is never handed over.
    #[tokio::test]
    async fn files_and_kages_own_notice_do_not_depend_on_the_rewrite() {
        use crate::bot::teloxide_runner::upload_receipt_tests::{file, Api, Reply};
        for answer in [Ok(IN_CHINESE), Err("timeout")] {
            let api = Api::start(vec![Reply::Ok]).await;
            let dir = tempfile::tempdir().unwrap();
            let path = file(dir.path(), 256);
            let (mut sched, _) = limit_scheduler(dir.path(), "", 7, &api.url);
            Arc::get_mut(&mut sched).unwrap().bot = api.bot();
            let asked = answer_rewrites(&mut sched, Default::default(), answer);
            let agent = sched.agents[1].clone();
            let job = heavy_job(dir.path());
            let reply = format!("{IN_ENGLISH}\n[KAGE_SEND_FILE: {}]\n[KAGE_SCHEDULE: in=soon, say=x]", path.display());
            let tag = CronLogTag { job: "j", kind: "do", model: None };
            sched.send_to_thread_with_overflow(&agent, &reply, Some((&job, Utc::now())), Some(tag)).await;

            assert_eq!(api.counts().0, 1, "{answer:?}: the file is sent once");
            let asked = asked.lock().unwrap().clone();
            assert_eq!(asked.len(), 1, "{answer:?}");
            assert!(!asked[0].contains("沒有排進去") && !asked[0].contains("sample.bin"), "{answer:?}: {}", asked[0]);
            let rows = crate::bot::pipeline::read_recent_conversation_turns(&agent.handle.repo_path, 1);
            let text = rows[0]["text"].as_str().unwrap();
            assert!(text.starts_with(answer.unwrap_or(IN_ENGLISH)), "{answer:?}: {text}");
            assert!(text.contains("沒有排進去") && text.ends_with("不要當作它已經排好了。"), "{answer:?}: the refusal must reach the reader: {text}");
        }
    }

    /// The round that works another agent's answer in starts later, with the
    /// whole limit again: it must not read the first round's end time.
    #[test]
    fn the_second_round_prompt_drops_the_first_rounds_limit() {
        let src = include_str!("scheduler.rs");
        let code = strip_comment_lines(&src[..src.find("#[cfg(test)]").unwrap()]);
        let f = fn_body(&code, "fire_dispatch");
        assert!(f.contains(&["relay_base_prompt(&relay_base, ", "&limit_line)"].concat()), "{f}");
        let sent = f.find(&["let relay_prompt = ", "if midway_sent.is_empty()"].concat()).expect("what the second round gets");
        assert!(f.find(&["relay_base_prompt(&relay_base, ", "&limit_line)"].concat()).unwrap() < sent);
    }

    #[test]
    fn fire_dispatch_runs_the_tiers_model_and_effort() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        let f = &body[body.find("async fn fire_dispatch").unwrap()..];
        let f = &f[..f.find(".dispatch_ephemeral(").unwrap()];
        assert!(f.contains(&format!("{}(job).await", "self.tier_choice")), "fire_dispatch must resolve the tier");
        assert!(f.contains(&format!("{}(", "resolve_dispatcher_for")), "the tier's model must build its dispatcher");
        assert!(
            f.contains(&format!("{}.unwrap_or_else(", "tier_effort")),
            "the tier's effort must reach the dispatch"
        );
    }

    #[test]
    fn main_wires_the_agent_kind_resolver_into_the_scheduler() {
        let main = include_str!("../main.rs");
        let main = &main[..main.find("#[cfg(test)]").unwrap_or(main.len())];
        assert!(main.contains(&format!(".{}(agent_kind_resolver)", "with_agent_kind_resolver")));
        assert!(main.contains(&format!("{}::current_kind(", "model_admin")));
    }

    #[test]
    fn main_hands_the_scheduler_what_the_config_says_about_tiers() {
        let main = include_str!("../main.rs");
        let main = &main[..main.find("#[cfg(test)]").unwrap_or(main.len())];
        let call = format!(".{}(cfg.schedule_tiers.clone())", "with_tier_settings");
        assert!(main.lines().any(|l| l.trim() == call), "main.rs does not pass schedule_tiers on");
    }

    /// Which dispatcher ran a turn, and at what effort.
    struct Named {
        name: String,
        ran: Arc<std::sync::Mutex<Vec<(String, EffortLevel)>>>,
    }

    #[async_trait::async_trait]
    impl AgentDispatcher for Named {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
        ) -> Result<crate::bot::dispatcher::AgentResponse, crate::bot::dispatcher::DispatchError> {
            unreachable!("a scheduled turn names its effort")
        }

        async fn dispatch_ephemeral(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
            effort: EffortLevel,
        ) -> Result<crate::bot::dispatcher::AgentResponse, crate::bot::dispatcher::DispatchError> {
            self.ran.lock().unwrap().push((self.name.clone(), effort));
            Ok(crate::bot::dispatcher::AgentResponse { text: super::super::quiet::MARKER.into(), actual_model: None })
        }
    }

    /// Fire one job of a claude agent, written the way it stands in
    /// schedule.yaml, under these tier settings: what ran it. `conversation`
    /// is the dispatcher the agent's conversation uses.
    async fn ran_on(settings: &str, fields: &str) -> Vec<(String, u8)> {
        use crate::config::DispatcherKind as K;
        let dir = tempfile::tempdir().unwrap();
        let cron = dir.path().join("cron");
        std::fs::create_dir_all(&cron).unwrap();
        std::fs::write(
            cron.join("schedule.yaml"),
            format!("version: 1\njobs:\n- name: j\n  schedule: !daily_at \"08:00\"\n  agent: 寫手\n{fields}"),
        )
        .unwrap();
        std::fs::write(cron.join("list.json"), r#"{"items":[{"id":"1","title":"a","spec":"s","tier":"重","verify":"exit 0"}]}"#).unwrap();
        let ran = Arc::new(std::sync::Mutex::new(Vec::new()));
        let built = ran.clone();
        let factory: DispatcherFactory = Arc::new(move |kind, model| {
            let name = format!("{} {}", crate::bot::vendor::Vendor::kind_label(kind), model.unwrap_or_default());
            let own: Arc<dyn AgentDispatcher> = Arc::new(Named { name, ran: built.clone() });
            Box::pin(async move { Ok(own) })
        });
        let bot = teloxide::Bot::new("123:isolated-test").set_api_url(NO_TELEGRAM.parse().unwrap());
        let sched = Arc::new(
            CronScheduler::new(
                CronStore::load(dir.path()).unwrap(),
                Arc::new(Named { name: "conversation".into(), ran: ran.clone() }),
                Arc::new(crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap()),
                vec![lane_agent(dir.path(), "寫手")],
                crate::bot::outbound::Tg::new(bot),
                -100,
            )
            .with_dispatcher_factory(factory)
            .with_agent_kind_resolver(Arc::new(|_| Box::pin(async { Some(K::Claude) })))
            .with_tier_settings(serde_yaml::from_str(settings).unwrap()),
        );
        let job = sched.store.lock().await.jobs[0].clone();
        let now = Utc::now();
        sched.fire_traced(&job, now, now, RunTrigger::Scheduled).await;
        // A work list goes on in the background after the fire returned.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while ran.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "no model turn: {fields}");
            time::sleep(Duration::from_millis(20)).await;
        }
        let got = ran.lock().unwrap().iter().map(|(name, effort)| (name.clone(), effort.as_u8())).collect();
        got
    }

    /// From schedule.yaml and config.yaml to the dispatcher that ran the turn.
    #[tokio::test]
    async fn a_fired_job_runs_on_the_model_its_tier_and_the_config_say() {
        const HEAVY_IS_OPUS: &str = "claude:\n  heavy: { model: opus, effort: 4 }\n  light: { effort: 1 }\n";
        let turn = |own: &str| format!("  prompt: p\n{own}");
        let stage = |own: &str| format!("  pipeline:\n    stages:\n    - prompt: p\n{own}");
        let list = "  worklist:\n    file: list.json\n    deadline: \"23:59\"\n".to_string();
        for (settings, fields, want) in [
            ("{}", turn(""), ("conversation", 3)),
            ("{}", turn("  tier: 輕\n"), ("claude sonnet", 2)),
            ("{}", turn("  tier: 中\n"), ("conversation", 3)),
            ("{}", turn("  tier: 重\n"), ("conversation", 5)),
            ("{}", turn("  tier: 輕\n  model: same\n"), ("conversation", 2)),
            ("{}", turn("  model: same\n  dispatcher: codex\n"), ("conversation", 3)),
            ("{}", turn("  tier: 重\n  model: gpt-6-astra\n  dispatcher: codex\n"), ("codex gpt-6-astra", 5)),
            ("{}", list.clone(), ("conversation", 5)),
            ("{}", stage("      model: same\n      dispatcher: codex\n"), ("conversation", 3)),
            (HEAVY_IS_OPUS, turn("  tier: 重\n"), ("claude opus", 4)),
            (HEAVY_IS_OPUS, turn("  tier: 輕\n"), ("claude sonnet", 1)),
            (HEAVY_IS_OPUS, turn("  tier: 重\n  model: same\n"), ("conversation", 4)),
            (HEAVY_IS_OPUS, turn("  tier: 重\n  effort: 2\n"), ("claude opus", 2)),
            (HEAVY_IS_OPUS, turn(""), ("conversation", 3)),
            (HEAVY_IS_OPUS, list, ("claude opus", 4)),
        ] {
            let got = ran_on(settings, &fields).await;
            assert_eq!(got, [(want.0.to_string(), want.1)], "{settings:?}\n{fields}");
        }
    }

    #[test]
    fn the_cron_prompt_carries_the_pending_line() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        let f = &body[body.find("async fn fire_dispatch").unwrap()..];
        let f = &f[..f.find("dispatch_ephemeral").unwrap()];
        assert!(f.contains(&format!("{}(&guard.jobs", "format_self_pending")));
        assert!(f.contains(&format!("{}{}", "{self_pending}", "以下為任務提示")));
    }

    #[test]
    fn disabled_jobs_are_skipped() {
        let store = store_with(vec![CronJob {
            id: None,
            name: "x".into(),
            schedule: Schedule::IntervalSeconds(60),
            agent: "supervisor".into(),
            prompt: "hi".into(),
            notify_only: false,
            message: None,
            weekdays: vec![],
            enabled: false,
            created_by: None,
            description: None,
            dispatcher: None,
            effort: None,
            tier: None,
            limit_minutes: None,
            render_model: None,
            model: None,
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
        }]);
        let (job, _) = next_due_job(&store, iso("2026-05-16T05:00:00Z"));
        assert!(job.is_none());
    }

    #[test]
    fn earliest_due_wins() {
        let store = store_with(vec![
            CronJob {
                id: None,
                name: "later".into(),
                schedule: Schedule::DailyAt("23:00".into()),
                agent: "supervisor".into(),
                prompt: "p".into(),
                notify_only: false,
                message: None,
                weekdays: vec![],
                enabled: true,
                created_by: None,
                description: None,
                dispatcher: None,
                effort: None,
                tier: None,
                limit_minutes: None,
                render_model: None,
                model: None,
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
            },
            CronJob {
                id: None,
                name: "sooner".into(),
                schedule: Schedule::IntervalSeconds(60),
                agent: "supervisor".into(),
                prompt: "p".into(),
                notify_only: false,
                message: None,
                weekdays: vec![],
                enabled: true,
                created_by: None,
                description: None,
                dispatcher: None,
                effort: None,
                tier: None,
                limit_minutes: None,
                render_model: None,
                model: None,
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
            },
        ]);
        // 60s job has no last_run → next_fire = now + 60s, well before
        // 23:00. With now = 05:00 UTC neither is due yet; selection
        // returns None plus a sleep ≤ 60s.
        let (job, sleep) = next_due_job(&store, iso("2026-05-16T05:00:00Z"));
        assert!(job.is_none());
        assert!(sleep <= HEARTBEAT_MAX_SLEEP);
    }

    #[test]
    fn past_due_returns_immediately() {
        let mut store = store_with(vec![CronJob {
            id: None,
            name: "x".into(),
            schedule: Schedule::IntervalSeconds(60),
            agent: "supervisor".into(),
            prompt: "p".into(),
            notify_only: false,
            message: None,
            weekdays: vec![],
            enabled: true,
            created_by: None,
            description: None,
            dispatcher: None,
            effort: None,
            tier: None,
            limit_minutes: None,
            render_model: None,
            model: None,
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
        }]);
        // Mark "ran 5 minutes ago" so the next slot was 4 minutes ago.
        store.state.last_run.insert(
            "x".into(),
            iso("2026-05-16T04:55:00Z"),
        );
        let (job, sleep) = next_due_job(&store, iso("2026-05-16T05:00:00Z"));
        assert!(job.is_some());
        assert_eq!(sleep, Duration::ZERO);
    }

    #[test]
    fn append_pending_notice_creates_dir_and_appends_taiwan_time() {
        let dir = tempfile::tempdir().unwrap();
        let when = iso("2026-06-29T01:10:00Z").with_timezone(&taipei_offset());
        append_pending_notice(dir.path(), when, "晨間簡報", "memory/briefs/2026-06-29/0910-x.md");
        append_pending_notice(dir.path(), when, "第二個", "memory/briefs/2026-06-29/0910-y.md");

        let notices = dir.path().join("memory").join("briefs").join(".pending-notices");
        let body = std::fs::read_to_string(&notices).unwrap();
        // Two appended lines, Taiwan wall-clock (09:10 not 01:10), job name + path.
        assert_eq!(body.lines().count(), 2, "both notices appended");
        assert!(body.contains("2026-06-29 09:10 cron「晨間簡報」完成 → memory/briefs/2026-06-29/0910-x.md"));
        assert!(body.contains("cron「第二個」完成"));
        assert!(!body.contains("01:10"), "must use Taiwan time, not UTC");
    }

    fn override_job(d: Option<crate::config::DispatcherKind>, m: Option<&str>) -> CronJob {
        CronJob {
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
            model: m.map(|s| s.to_string()),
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
        }
    }

    #[tokio::test]
    async fn resolve_job_dispatcher_fire_time_rules() {
        use crate::bot::dispatcher::MockDispatcher;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let fallback: Arc<dyn AgentDispatcher> = Arc::new(MockDispatcher::returning("router"));
        let cache = Mutex::new(HashMap::new());

        // 1. No override → fallback (factory never consulted).
        let plain = override_job(None, None);
        let d = resolve_job_dispatcher(&plain, &fallback, None, &cache).await;
        assert!(Arc::ptr_eq(&d, &fallback));

        // 2. Override set but no factory → fail-open to fallback.
        let job = override_job(Some(crate::config::DispatcherKind::Claude), Some("opus"));
        let d = resolve_job_dispatcher(&job, &fallback, None, &cache).await;
        assert!(Arc::ptr_eq(&d, &fallback));

        // 3. Factory builds once; the second resolve is a cache hit.
        let builds = Arc::new(AtomicUsize::new(0));
        let builds_c = builds.clone();
        let factory: DispatcherFactory = Arc::new(move |_k, _m| {
            let builds = builds_c.clone();
            Box::pin(async move {
                builds.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(MockDispatcher::returning("dedicated")) as Arc<dyn AgentDispatcher>)
            })
        });
        let d1 = resolve_job_dispatcher(&job, &fallback, Some(&factory), &cache).await;
        let d2 = resolve_job_dispatcher(&job, &fallback, Some(&factory), &cache).await;
        assert!(!Arc::ptr_eq(&d1, &fallback), "override must not be the router");
        assert!(Arc::ptr_eq(&d1, &d2), "same (kind, model) reuses the cached instance");
        assert_eq!(builds.load(Ordering::SeqCst), 1, "factory called exactly once");

        // 3b. A DIFFERENT model builds its own instance.
        let job_b = override_job(Some(crate::config::DispatcherKind::Claude), Some("fable"));
        let d3 = resolve_job_dispatcher(&job_b, &fallback, Some(&factory), &cache).await;
        assert!(!Arc::ptr_eq(&d3, &d1));
        assert_eq!(builds.load(Ordering::SeqCst), 2);

        // 4. Factory error → fail-open to fallback (job still fires on router).
        let failing: DispatcherFactory =
            Arc::new(|_k, _m| Box::pin(async { Err("boom".to_string()) }));
        let job_c = override_job(Some(crate::config::DispatcherKind::Gemini), Some("g"));
        let d4 = resolve_job_dispatcher(&job_c, &fallback, Some(&failing), &cache).await;
        assert!(Arc::ptr_eq(&d4, &fallback));
    }

    /// A job on a tier or a pinned model gets a dispatcher of its own, built
    /// long after boot handed the gate to the router.
    #[tokio::test]
    async fn a_jobs_own_dispatcher_knows_the_gate() {
        use crate::bot::approval::ApprovalGate;
        #[derive(Default)]
        struct Gated(std::sync::atomic::AtomicUsize);
        #[async_trait::async_trait]
        impl AgentDispatcher for Gated {
            async fn dispatch(&self, _a: &LoadedAgent, _r: &str, _t: &str) -> Result<crate::bot::dispatcher::AgentResponse, crate::bot::dispatcher::DispatchError> {
                Ok(crate::bot::dispatcher::AgentResponse::text_only("x"))
            }
            async fn set_approval_gate(&self, _gate: Arc<dyn ApprovalGate>) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        struct Gate;
        #[async_trait::async_trait]
        impl ApprovalGate for Gate {
            async fn check_and_approve(&self, _r: crate::permissions::ToolRequest) -> crate::permissions::Decision { crate::permissions::Decision::DenyOnce }
            async fn has_denials(&self, _a: &str, _v: &str) -> bool { true }
        }
        let made = Arc::new(Gated::default());
        let hand_out = made.clone();
        let factory: DispatcherFactory = Arc::new(move |_kind, _model| {
            let d: Arc<dyn AgentDispatcher> = hand_out.clone();
            Box::pin(async move { Ok(d) })
        });
        let cache: OverrideCache = Mutex::new(HashMap::new());
        let router: Arc<dyn AgentDispatcher> = Arc::new(Gated::default());
        let gated = with_gate(factory, Arc::new(Gate));
        resolve_dispatcher_for(crate::config::DispatcherKind::CodexAppServer, "some-model", &router, Some(&gated), &cache).await;
        assert_eq!(made.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Call site: the scheduler is given the factory that does this.
        let main = include_str!("../main.rs");
        let call = [".with_dispatcher_factory(kage::cron::scheduler::", "with_gate(dispatcher_factory, gate))"].concat();
        assert!(main.lines().any(|l| l.trim() == call), "main.rs hands the scheduler a factory without the gate");
    }

    #[tokio::test]
    async fn latest_sentinel_resolution_reaches_factory() {
        // Task A mechanism: the `latest` sentinel resolves per vendor before
        // hitting the factory — codex omits the model (None → codex default),
        // claude pins its flagship alias, concrete ids pass through.
        use crate::bot::dispatcher::MockDispatcher;
        use crate::config::DispatcherKind;

        let fallback: Arc<dyn AgentDispatcher> = Arc::new(MockDispatcher::returning("router"));
        let cache = Mutex::new(HashMap::new());
        let calls = Arc::new(Mutex::new(Vec::<(DispatcherKind, Option<String>)>::new()));
        let calls_c = calls.clone();
        let factory: DispatcherFactory = Arc::new(move |k, m: Option<String>| {
            let calls = calls_c.clone();
            Box::pin(async move {
                calls.lock().await.push((k, m));
                Ok(Arc::new(MockDispatcher::returning("built")) as Arc<dyn AgentDispatcher>)
            })
        });

        let _ = resolve_dispatcher_for(
            DispatcherKind::CodexAppServer, "latest", &fallback, Some(&factory), &cache,
        )
        .await;
        let _ = resolve_dispatcher_for(
            DispatcherKind::Claude, "latest", &fallback, Some(&factory), &cache,
        )
        .await;
        let _ = resolve_dispatcher_for(
            DispatcherKind::CodexAppServer, "gpt-5.6-sol", &fallback, Some(&factory), &cache,
        )
        .await;

        let recorded = calls.lock().await.clone();
        assert_eq!(
            recorded,
            vec![
                (DispatcherKind::CodexAppServer, None), // latest → omit (codex default)
                (DispatcherKind::Claude, Some("fable".to_string())), // latest → flagship alias
                (DispatcherKind::CodexAppServer, Some("gpt-5.6-sol".to_string())), // passthrough
            ]
        );
    }

    #[test]
    fn the_cron_send_path_records_delivered_message_ids() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len())];
        let send = body.find("async fn send_to_thread_with_overflow").unwrap();
        let tail = &body[send..];
        let next_fn = tail[10..].find("\n    async fn ").map(|i| i + 10).unwrap_or(tail.len());
        let func = &tail[..next_fn];
        let rec = func
            .find(&["trace_cmd::", "record_delivery("].concat())
            .expect("cron 送出後要記下訊息 id");
        assert!(
            func[rec..rec + 250].contains(&["outcome.", "message_ids()"].concat()),
            "要記實際送出的 id"
        );
    }

    /// 夜班第二輪清單 6：工作清單在背景 task 跑，沒有本輪號碼，早報的
    /// record_delivery 會被丟掉。start_worklist 要給它一個號碼。
    #[test]
    fn a_worklist_run_has_a_turn_number() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len())];
        let f = body.find(&["async fn ", "start_worklist("].concat()).unwrap();
        let func = &body[f..f + body[f..].find("\n    }\n").unwrap()];
        assert!(
            func.contains(&["let trace = crate::trace::TraceId::", "for_cron(job.id, &job.name"].concat()),
            "{func}"
        );
        assert!(
            func.contains(&["tokio::spawn(crate::trace::", "scope(\n            trace,"].concat()),
            "背景 task 要包在號碼裡：{func}"
        );
    }

    #[test]
    fn a_scheduled_turn_relays_kage_ask_before_posting() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len())];
        let f = body.find("async fn fire_dispatch").expect("fire_dispatch");
        let func = &body[f..f + body[f + 10..].find("\n    async fn ").map(|i| i + 10).unwrap()];
        let relay = func
            .find(&["let response = crate::bot::cross_agent::", "relay_for_scheduled_turn("].concat())
            .expect("排程回合要先 relay，且用 relay 後的回覆");
        let send = func[relay..].find("send_to_thread_with_overflow(").expect("send");
        assert!(send > 0, "relay 要在貼出最終回覆之前");
        let args = &func[relay..relay + 400];
        assert!(args.contains("&acting_role,"), "邊界用『這是誰要的』：{args}");
        assert!(args.contains("&self.agents,"), "{args}");
        assert!(args.contains("CRON_DISPATCH_ROLE,\n                    &relay_prompt,"), "整合要帶原任務（含已先送出的段）：{args}");
        assert!(
            func.contains(&["let acting_role = super::", "acting_role(job, agent);"].concat()),
            "角色來自 job 的 requested_by（沒有就退回最嚴）"
        );
        assert!(func.contains("{requested_line}"), "提示要告訴 agent 這是誰要的");
    }

    /// Bookings made by a scheduled turn inherit whom the job was for, and a
    /// `[KAGE_ASK]` from any path that did not relay never reaches the screen.
    #[test]
    fn the_cron_marker_handler_inherits_the_requester_and_strips_unasked_asks() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len())];
        let send = &body[body.find("async fn send_to_thread_with_overflow").unwrap()..];
        assert!(send.contains(&["overflow.and_then(|(job, _)| job.", "requested_by.as_ref())"].concat()));
        assert!(send.contains(&["self.handle_agent_markers(agent, text, ", "requested_by)"].concat()));
        let h = &body[body.find("async fn handle_agent_markers").unwrap()..];
        assert!(h.contains(&["apply_self_request(&agent.handle.name, req, ", "requested_by)"].concat()));
        let strip = h.find(&["cross_agent::", "extract_ask_markers(text)"].concat()).expect("剝掉沒問的 ASK");
        let process = h.find(&["agent_reply::", "process("].concat()).unwrap();
        assert!(strip < process);
    }

    #[test]
    fn cron_files_go_out_whatever_happened_to_the_text() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len())];
        let send = &body[body.find("async fn send_to_thread_with_overflow").unwrap()..];
        let send = &send[..send.find("\n    /// ").unwrap_or(send.len())];

        let call = send
            .find(&["self.send_marker_", "attachments("].concat())
            .expect("要送檔案");
        // 最後一個分支（一般送出失敗）之後才呼叫＝在 match 外面，三種結果都會送。
        let last_arm = send
            .find(&["Err(e) =", "> warn!("].concat())
            .or_else(|| send.find(&["Err(e) =", ">"].concat()))
            .expect("送出失敗的分支應存在");
        let too_long = send
            .find(&["Err(SendError::", "TooLongForChunked"].concat())
            .expect("太長改 HTML 的分支應存在");
        assert!(
            call > last_arm && call > too_long,
            "檔案只在文字送成功時才送，文字一失敗附件就靜默消失（10/27 v6）"
        );

        let att = &body[body.find("async fn send_marker_attachments").unwrap()..];
        let att = &att[..att.find("\n    /// ").unwrap_or(att.len())];
        assert!(
            att.contains(&["record_", "document("].concat()),
            "送不出去的檔案要進 tg_outbox 排隊重送，不能只寫一行 warn"
        );
    }

    #[test]
    fn the_cron_send_path_strips_and_books_schedule_markers() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];

        let send = body
            .find("async fn send_to_thread_with_overflow")
            .expect("cron 的送出函式應存在");
        let tail = &body[send..];
        let strip = tail
            .find("handle_agent_markers")
            .expect("cron 送出前必須處理 agent 標記，否則標記會直接出現在畫面上");
        let sender = tail.find("sender\n            .send_long(").or_else(|| tail.find(".send_long(")).expect("要有實際送出");
        assert!(
            strip < sender,
            "剝除必須排在送出之前，否則使用者還是會看到標記"
        );

        assert!(
            body.contains(&format!("{}(&agent.handle.name", "apply_self_request")),
            "cron 路徑必須真的把 agent 要的後續排進 store，不能只是把標記吃掉"
        );
        assert!(
            body.contains("describe_rejects(&rejects)"),
            "排不進去的必須回報給 agent，否則它以為排好了"
        );

        assert!(
            body.contains("agent_reply::process("),
            "cron 必須走共用的回覆處理器"
        );
        for func in [
            "extract_send_file_markers",
            "extract_remember_markers",
            "extract_schedule_markers",
        ] {
            assert!(
                !body.contains(func),
                "cron 又自己抽了一次標記（{func}）——共用處理器存在的意義就是不要有第二份"
            );
        }
        // 剝掉卻不送，比留在畫面上更糟：畫面上的標記至少還告訴他有東西要來。
        //
        // ⚠️ 這兩條要斷言在**呼叫點**，不是在整個檔案裡找得到那個名字——
        // 第一版寫成 `body.contains("send_marker_attachments")`，而函式定義
        // 本身就在 body 裡，所以把呼叫拿掉之後測試照樣綠。突變才抓到。
        // 「測了函式，沒測呼叫點」正是這個 repo 最常見的假守衛。
        let send_fn = body
            .find("async fn send_to_thread_with_overflow")
            .expect("cron 的送出函式應存在");
        let send_body = &body[send_fn..];
        let send_end = send_body
            .find("\n    /// ")
            .unwrap_or(send_body.len());
        let send_body = &send_body[..send_end];
        assert!(
            send_body.contains("self.send_marker_attachments("),
            "[KAGE_SEND_FILE] 剝掉之後必須真的把檔案送出去，而且要在送出文字的地方呼叫"
        );

        let marker_fn = body
            .find("async fn handle_agent_markers")
            .expect("標記處理函式應存在");
        let marker_end = body[marker_fn..]
            .find("\n    /// ")
            .map(|i| marker_fn + i)
            .unwrap_or(body.len());
        assert!(
            body[marker_fn..marker_end].contains("append_memory_notes("),
            "[KAGE_REMEMBER] 剝掉之後必須真的寫進記憶"
        );
    }

    /// 所有 cron 回覆都必須經過那個唯一的送出函式。
    ///
    /// 上面那條守衛只保護 `send_to_thread_with_overflow` 一個地方；它成立的前提
    /// 是沒有人繞過它直接送。多開一條路線，標記就會從那條漏出去——而那正是這個
    /// bug 第一次發生的方式。
    #[test]
    fn no_cron_reply_bypasses_the_single_send_function() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        // `render_and_send_html` 送的是附件不是訊息文字，標記在 HTML 裡不會被
        // 當成指令執行，且它的內容一律先經過上面那條路。其餘一律要走 sender。
        let direct = body.matches("send_long(").count();
        assert_eq!(
            direct, 1,
            "只允許 send_to_thread_with_overflow 這一個 send_long 呼叫點；\
             多一條就會有一條沒剝標記的路"
        );
    }

    #[test]
    fn quiet_cron_replies_are_not_sent() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let send = fn_body(body, "send_to_thread_with_overflow");
        let markers = send.find(&format!("self.{}(agent, text, requested_by)", "handle_agent_markers")).expect("先處理標記");
        let check = send.find(&format!("quiet::{}(", "is_quiet")).expect("送出前要判斷安靜");
        let out = send.find(&format!(".{}(", "send_long")).expect("要有實際送出");
        assert!(markers < check && check < out, "順序必須是：剝標記 → 判斷安靜 → 送出");
        let branch = &send[check..out];
        assert!(branch.contains(&["return Delivery::", "Quiet"].concat()), "安靜時要在送出前就回去，不能只是記一筆");

        for caller in ["fire_dispatch", "fire_pipeline"] {
            let f = fn_body(body, caller);
            let call = format!("let delivery = self.{}(", "send_to_thread_with_overflow");
            assert!(f.contains(&call), "{caller} 要拿送出結果");
            assert!(f.contains(&format!("\"{}\": !sent", "quiet")), "{caller} 的稽核要記 quiet");
            assert!(f.contains(&format!("job.render_html && {}", "sent")), "{caller} 安靜時不補 HTML");
        }
        let fire = fn_body(body, "fire_dispatch");
        assert!(
            fire.contains(&format!("quiet::{}", "PROMPT_HINT")),
            "cron 任務指示要告訴 agent 什麼時候用 [KAGE_QUIET]"
        );
    }

    /// 排程任務指示要帶中途送出的用法（只給能中途送的廠商）：fire_dispatch 在組指示之前
    /// 取得廠商種類、指示裡接 midway::prompt_hint。守衛剝註解、needle 執行時拼接。
    #[test]
    fn fire_dispatch_tells_capable_vendors_about_midway_send() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let fire = fn_body(body, "fire_dispatch");
        let code: String = fire
            .lines()
            .map(|l| match l.find("//") { Some(i) => &l[..i], None => l })
            .collect::<Vec<_>>()
            .join("\n");
        let hint = format!("midway::{}(kind)", "prompt_hint");
        let at = code.find(&hint).expect("fire_dispatch 要把 midway_kind 取得的種類傳給 midway::prompt_hint");
        let kind = code.find(&format!("self.{}(", "midway_kind")).expect("要先取得這回合的廠商種類");
        let prompt = code.find(&format!("let prompt = {}!(", "format")).expect("組指示");
        assert!(kind < prompt, "種類要在組指示之前取得");
        assert!(prompt < at, "提示要放進指示的 format! 參數裡");
        let run = code.find(&format!(".{}(", "dispatch_ephemeral")).expect("派工");
        assert!(at < run, "提示要在派工之前就進了指示");
    }

    #[test]
    fn cron_replies_are_written_to_the_conversation_log() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let send = fn_body(body, "send_to_thread_with_overflow");
        let log_call = ["log_cron_", "turn("].concat();
        let markers = send.find(&format!("self.{}(agent, text, requested_by)", "handle_agent_markers")).expect("先處理標記");
        let log = send.find(&log_call).expect("sender 要寫流水帳");
        let quiet_return = send.find(&["return Delivery::", "Quiet"].concat()).expect("安靜返回");
        assert!(markers < log && log < quiet_return, "順序：剝標記 → 記流水帳 → 安靜返回");
        // Stray words removed while the markers were processed ride into that
        // log row; a quiet reply was never on screen, so it records none.
        let count = send
            .find(&["if quiet { 0 } else { ", "stray_removed }"].concat())
            .expect("流水帳要帶送出前拿掉的怪字數");
        assert!(log < count && count < quiet_return, "怪字數要交給這一次的流水帳呼叫");

        for (caller, kind) in [("fire_dispatch", "do"), ("fire_pipeline", "pipeline")] {
            let f = fn_body(body, caller);
            assert!(f.contains(&format!("kind: \"{kind}\"")), "{caller} 要標 kind={kind}");
            assert!(f.contains(&format!("Some((job, started)), {}", "Some(tag))")), "{caller} 要把標籤交給 sender");
        }
        let notify = fn_body(body, "fire_notify");
        assert!(notify.contains(&log_call), "say=／notify_only 也要記");
        assert!(notify.contains(&format!("kind: \"{}\"", "say")));
        let helper = fn_body(body, "log_cron_turn");
        assert!(helper.contains(&format!("pipeline::{}(", "append_cron_turn")), "要真的寫檔");
    }

    /// Body of `fn <name>` in the non-test source.
    fn fn_body<'a>(src: &'a str, name: &str) -> &'a str {
        let start = src.find(&format!("fn {name}")).unwrap_or_else(|| panic!("fn {name} missing"));
        let rest = &src[start..];
        let end = rest[1..].find("\n    async fn ").or_else(|| rest[1..].find("\n    pub async fn ")).map(|e| e + 1).unwrap_or(rest.len());
        &rest[..end]
    }

    #[test]
    fn one_time_reminders_go_out_with_buttons_and_come_back() {
        let src = include_str!("scheduler.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let notify = fn_body(body, "fire_notify");
        for needle in [format!("ack::{}(job)", "wants_buttons"), format!("ack::{}(message_id", "on_posted"), format!("{}(agent, id, &job.picks, msg)", "send_with_ack_buttons")] {
            assert!(notify.contains(&needle), "fire_notify must call {needle}");
        }
        let send = fn_body(body, "send_with_ack_buttons");
        assert!(send.contains(&format!("ack::{}(id, picks)", "button_rows")), "the keyboard must be built from the job's options");
        let nudge = fn_body(body, "nudge_reminders");
        assert!(nudge.contains(&format!("{}(agent, id, &picks, ", "send_with_ack_buttons")), "a repost must carry the same options");
        assert!(nudge.contains(&format!("ack::{}(&message, &ack, &picks)", "repost_text")), "a repost of a question must not say 做完了");
        assert!(nudge.contains(&format!("find(|a| a.handle.name {} agent_name)", "==")), "a repost goes to the job's own agent");
        let run = fn_body(body, "run(");
        assert!(run.contains(&format!("self.{}(now)", "nudge_reminders")), "the scheduler loop must sweep follow-ups");
        let nudge = fn_body(body, "nudge_reminders");
        assert!(nudge.contains(&format!("ack::{}(a, message_id, now)", "after_repost")), "a repost must be recorded");
    }



    fn next_due_job(store: &CronStore, now: chrono::DateTime<Utc>) -> (Option<CronJob>, Duration) {
        next_due_job_skipping(store, now, &Default::default(), &Default::default())
    }

    struct GateDispatcher {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        hold: String,
        gate: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl AgentDispatcher for GateDispatcher {
        async fn dispatch(
            &self,
            agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
        ) -> Result<crate::bot::dispatcher::AgentResponse, crate::bot::dispatcher::DispatchError> {
            self.seen.lock().unwrap().push(agent.handle.name.clone());
            if agent.handle.name == self.hold {
                self.gate.notified().await;
            }
            Ok(crate::bot::dispatcher::AgentResponse { text: "好".into(), actual_model: None })
        }
    }

    fn lane_agent(dir: &std::path::Path, name: &str) -> LoadedAgent {
        let repo = dir.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        LoadedAgent {
            handle: crate::agents::AgentHandle { name: name.into(), repo_path: repo },
            boundary: Default::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    #[tokio::test]
    async fn a_long_turn_of_one_agent_does_not_hold_up_another() {
        let dir = tempfile::tempdir().unwrap();
        let cron = dir.path().join("cron");
        std::fs::create_dir_all(&cron).unwrap();
        std::fs::write(
            cron.join("schedule.yaml"),
            "version: 1\njobs:\n  - name: 編輯長回合\n    schedule: !once_at \"2026-10-25T04:06:00+00:00\"\n    agent: 故事編輯室\n    prompt: 寫兩章\n  - name: 總管排程\n    schedule: !once_at \"2026-10-25T04:16:00+00:00\"\n    agent: 總管\n    prompt: 看一下\n",
        )
        .unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let gate = Arc::new(tokio::sync::Notify::new());
        let bot = teloxide::Bot::new("123:isolated-test").set_api_url("http://127.0.0.1:9".parse().unwrap());
        let sched = Arc::new(CronScheduler::new(
            CronStore::load(dir.path()).unwrap(),
            Arc::new(GateDispatcher { seen: seen.clone(), hold: "故事編輯室".into(), gate: gate.clone() }),
            Arc::new(crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap()),
            vec![lane_agent(dir.path(), "故事編輯室"), lane_agent(dir.path(), "總管")],
            crate::bot::outbound::Tg::new(bot),
            0,
        ));
        let lp = tokio::spawn(sched.clone().run());
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !seen.lock().unwrap().iter().any(|a| a == "總管") {
            assert!(std::time::Instant::now() < deadline, "編輯還在跑，總管的排程被拖住了：{:?}", seen.lock().unwrap());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let held_fires = seen.lock().unwrap().iter().filter(|a| *a == "故事編輯室").count();
        assert_eq!(held_fires, 1, "飛行中的 once_at 不可被迴圈重抓");
        gate.notify_waiters();
        lp.abort();
    }

    #[test]
    fn the_loop_spawns_fires_instead_of_awaiting_them() {
        let body = non_test_src();
        let run = &body[body.find("pub async fn run(").unwrap()..];
        let run = &run[..run.find("\n    }\n").unwrap()];
        assert!(!run.contains(&format!("self.{}(&job).await", "fire")), "迴圈不得再 await fire（會一個拖一個）");
        assert!(run.contains(&format!("self.{}(job, RunTrigger::Scheduled).await", "launch_due")), "迴圈要走 launch_due（先看 wait= 再 spawn）");
        assert!(run.contains(&format!("&mut guard, now, &{}", "flying")), "挑下一個要跳過飛行中的");
        let launch = &body[body.find("async fn launch_due(").unwrap()..];
        let launch = &launch[..launch.find("\n    }\n").unwrap()];
        assert!(!launch.contains(&format!("self.{}(&job).await", "fire")), "launch_due 也不得 await fire");
        let hold = launch.find(&format!("self.{}(&job, due).await", "hold_until_ready")).expect("先看 wait=");
        let spawn = launch.find(&format!("self.{}(job, due, trigger)", "spawn_fire")).expect("條件成立才 spawn_fire");
        assert!(hold < spawn, "先看條件、再起飛");
    }

    #[test]
    fn spawn_fire_takes_off_then_waits_for_its_lane_inside_the_task() {
        let body = non_test_src();
        let f = &body[body.find("fn spawn_fire(").unwrap()..];
        let f = &f[..f.find("\n    }\n").unwrap()];
        let take = f.find(&format!("lanes.{}(&job.name, job.id, &job.agent, &title)", "take_off")).expect("要先登記飛行中");
        assert!(
            f.contains(&format!("let title = crate::bot::joblist_view::{}(&job);", "job_title")),
            "起飛時要記下排程標題（/joblist 正在跑的排程用）"
        );
        let spawn = f.find("tokio::spawn(").expect("要 spawn");
        let enter = f.find(&format!("lanes.{}(Self::lane_for(&job), &job.agent)", "enter")).expect("要進跑道");
        let fire = f.find(&format!("me.{}(&job, due, trigger).await", "fire")).expect("要 fire");
        assert!(take < spawn && spawn < enter && enter < fire, "順序：登記→spawn→等跑道→fire");
        let mark = f.find(&format!("_flight.{}()", "mark_started")).expect("拿到跑道要標成已開始");
        assert!(enter < mark && mark < fire, "已開始要標在拿到跑道之後、fire 之前");
        assert!(f.contains("let _flight = flight;"), "飛行守衛要搬進 task，回合結束才除名");
    }

    #[test]
    fn lanes_by_job_kind() {
        use super::super::lanes::Lane;
        let dir = tempfile::tempdir().unwrap();
        let base = heavy_job(dir.path());
        assert_eq!(CronScheduler::lane_for(&base), Lane::Model);
        let mut say = base.clone();
        say.notify_only = true;
        assert_eq!(CronScheduler::lane_for(&say), Lane::Free, "say= 不排隊");
        let store: CronStore = {
            let cron = dir.path().join("w");
            std::fs::create_dir_all(cron.join("cron")).unwrap();
            std::fs::write(
                cron.join("cron/schedule.yaml"),
                "version: 1\njobs:\n  - name: 清單\n    schedule: !daily_at \"00:05\"\n    agent: 總管\n    worklist:\n      file: list.json\n      deadline: \"23:59\"\n",
            )
            .unwrap();
            CronStore::load(&cron).unwrap()
        };
        assert_eq!(CronScheduler::lane_for(&store.jobs[0]), Lane::Free, "清單啟動不排隊");
        let maint = non_test_src();
        assert!(maint.contains("if job.maintenance.is_some() {\n            Lane::Exclusive"), "維護獨佔");
    }

    /// K6：準備重啟中，會開回合的排程先不觸發、純提醒照發；門一開就恢復。
    #[test]
    fn while_restarting_only_plain_reminders_fire() {
        let base = heavy_job(tempfile::tempdir().unwrap().path());
        let turn = CronJob {
            id: None,
            name: "turn".into(),
            schedule: Schedule::OnceAt("2026-05-16T04:00:00+00:00".into()),
            agent: "fixture".into(),
            prompt: "x".into(),
            ..base.clone()
        };
        let say = CronJob {
            name: "say".into(),
            notify_only: true,
            message: Some("提醒".into()),
            schedule: Schedule::OnceAt("2026-05-16T04:30:00+00:00".into()),
            ..turn.clone()
        };
        let store = store_with(vec![turn, say]);
        let now = iso("2026-05-16T05:00:00Z");
        assert_eq!(next_due_job(&store, now).0.map(|j| j.name), Some("turn".into()), "precondition");
        let held: std::collections::HashSet<String> = held_while_restarting(&store.jobs).collect();
        assert_eq!(held, ["turn".to_string()].into(), "only the turn-opening job waits");
        let (job, _) = next_due_job_skipping(&store, now, &held, &Default::default());
        assert_eq!(job.map(|j| j.name), Some("say".into()), "the reminder still goes out");
    }

    /// A3：到點卻因重啟先不觸發的，記下原定時間；純提醒、真的在跑的、還沒到點的不算。
    #[test]
    fn due_but_held_lists_only_waiting_turns() {
        let base = heavy_job(tempfile::tempdir().unwrap().path());
        let turn = CronJob {
            id: None,
            name: "turn".into(),
            schedule: Schedule::OnceAt("2026-05-16T04:00:00+00:00".into()),
            agent: "fixture".into(),
            prompt: "x".into(),
            ..base.clone()
        };
        let running = CronJob { name: "running".into(), ..turn.clone() };
        let later = CronJob { name: "later".into(), schedule: Schedule::OnceAt("2026-05-16T09:00:00+00:00".into()), ..turn.clone() };
        let say = CronJob { name: "say".into(), notify_only: true, message: Some("提醒".into()), ..turn.clone() };
        let store = store_with(vec![turn, running, later, say]);
        let now = iso("2026-05-16T05:00:00Z");
        let flying: std::collections::HashSet<String> = ["running".to_string()].into();
        let held = due_but_held(&store, now, &flying);
        let names: Vec<&str> = held.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["turn"]);
        assert_eq!(held[0].due_at, iso("2026-05-16T04:00:00Z"));
    }

    /// 呼叫點：補跑那句在開回合之前說，純提醒不說。
    #[test]
    fn a_catch_up_is_announced_before_the_turn() {
        let body = non_test_src();
        let fire = &body[body.find(&["async fn ", "fire_traced("].concat()).expect("fire_traced")..];
        let fire = &fire[..fire.find("\n    }\n").expect("fire end")];
        let announce = fire
            .find(&["&& !job.notify_only {\n            self.", "announce_catch_up(job, started).await;"].concat())
            .expect("announce, skipping plain reminders");
        let dispatch = fire.find("if job.maintenance.is_some() {").expect("dispatch");
        assert!(announce < dispatch, "say it before the turn starts");
    }

    /// 呼叫點：run 迴圈挑 job 之前，門關著就把 held_while_restarting 併進跳過名單。
    #[test]
    fn the_run_loop_consults_the_restart_gate_before_picking() {
        let body = non_test_src();
        let run = &body[body.find(&["pub async fn ", "run("].concat()).expect("run loop")..];
        let run = &run[..run.find("\n    }\n").expect("run end")];
        let code: String = run
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let gate = code.find(&["g.", "in_progress()"].concat()).expect("gate check in run");
        let synced = code.find(&["guard.", "sync_external_edits()"].concat()).expect("re-read before building the skip set");
        assert!(gate < synced, "check → re-read");
        let noted = code
            .find(&["g.note_deferred(", "due_but_held(&guard, now, &flying))"].concat())
            .expect("due-but-held jobs are noted for the catch-up line");
        assert!(synced < noted, "re-read → note");
        let extend = code
            .find(&["flying.extend(", "held_while_restarting(&guard.jobs))"].concat())
            .expect("held jobs are added to the skip set");
        let pick = code.find(&["next_due_job_", "synced(&mut guard, now, &flying, &self.lanes.flying_ids())"].concat()).expect("pick");
        assert!(gate < extend && extend < pick, "check → extend → pick, in that order");
    }

    /// 審查第 1 輪 ⑥：重啟／重新建置進行中（含編譯中），工作清單不開新的一項——
    /// 等門開（這次取消，或重啟後接續）才開始；等的時候不算工作，排空不等它；
    /// 開始後登記成「還在處理」，做完才移除。
    #[tokio::test]
    async fn a_worklist_item_waits_for_the_restart_then_registers() {
        use crate::bot::restart_gate::{RestartGate, RestartKind, Work};
        let poll = Duration::from_millis(5);
        assert!(worklist_item_starts(None, "清單甲", poll).await.is_none(), "no gate: nothing to wait for");
        let dir = tempfile::tempdir().unwrap();
        let gate = RestartGate::new(dir.path().join("restart"));
        let open = worklist_item_starts(Some(&gate), "清單甲", poll).await;
        assert!(open.is_some() && gate.work().len() == 1, "open door: starts at once, registered");
        drop(open);
        gate.begin_build("owner", Utc::now()).unwrap();
        let g2 = gate.clone();
        let step = tokio::spawn(async move { worklist_item_starts(Some(&g2), "清單甲", Duration::from_millis(5)).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!step.is_finished(), "a build in progress holds the next item back");
        assert!(gate.work().is_empty(), "waiting is not work");
        gate.cancel("測試", Utc::now());
        let work = tokio::time::timeout(Duration::from_secs(5), step).await.expect("starts once it is over").unwrap();
        assert!(work.is_some());
        assert!(matches!(gate.work().as_slice(), [(Work::Worklist(n), _)] if n == "清單甲"));
        drop(work);
        assert!(gate.work().is_empty(), "done → no longer waited for");
        gate.begin(RestartKind::Restart, "owner", Utc::now()).unwrap();
        let g3 = gate.clone();
        let held = tokio::spawn(async move { worklist_item_starts(Some(&g3), "清單甲", Duration::from_millis(5)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!held.is_finished(), "a restart in progress holds it back too");
        held.abort();
    }

    /// 呼叫點：清單派工前先過 worklist_item_starts（重啟中等門、開始後登記到
    /// 這一輪做完）；緊接著的驗證是同一項的後半，不等門但一樣登記。
    #[test]
    fn worklist_dispatch_and_verify_register_with_the_restart_gate() {
        let body = non_test_src();
        let dispatch = fn_body(body, "dispatch(&self, item: &super::worklist::WorkItem");
        let release = dispatch.find(&["self.release_", "handoff();"].concat()).expect("the last item's hold goes first");
        let wait = dispatch
            .find(&["let work = ", "worklist_item_starts(self.sched.restart_gate.as_ref()"].concat())
            .expect("dispatch waits at the gate and keeps the registration");
        assert!(release < wait, "never wait at the gate while still holding the last item");
        let turn = dispatch.find(".dispatch_ephemeral(").expect("the turn");
        assert!(wait < turn, "wait → turn");
        // 審查第 2 輪 ④：派工成功的登記留給驗證，派工到驗證之間沒有空檔。
        let keep = dispatch
            .find(&["*self.handoff.lock()", ".unwrap_or_else(|p| p.into_inner()) = work;"].concat())
            .expect("a dispatched item stays registered until its verify");
        assert!(turn < keep);
        let verify = fn_body(body, "verify(&self, item: &super::worklist::WorkItem");
        let handed = verify.find(&["let _handed_over = ", "self.take_handoff();"].concat()).expect("verify takes the hold over");
        let reg = verify.find(&["let work = ", "self.sched.restart_gate"].concat()).expect("verify is registered");
        assert!(verify[reg..].contains(&["start_work(", "Work::Worklist("].concat()));
        let run = verify.find("run_verify(").expect("runs it");
        assert!(handed < run && reg < run, "register → run");
        // Review ：驗證回來，登記放回 env（存「完成」之前不放）。
        let back = verify
            .find(&["*self.handoff.lock()", ".unwrap_or_else(|p| p.into_inner()) = work;"].concat())
            .expect("a verified item stays registered until the list moves on");
        assert!(run < back, "run → hand the registration back");
        let sleep = fn_body(body, "sleep_until(&self, t: chrono::DateTime<Utc>)");
        assert!(sleep.contains(&["self.release_", "handoff();"].concat()), "waiting for the next try is not work on the item");
    }

    /// Review ：驗證回來、清單還沒存「完成」的那一下也還在做這一項——登記留給
    /// env，下一次派工／等時間／清單跑完（env 收掉）才放；不然剛好在那一下重啟，開機會把
    /// 做完的這一項再做一次。
    #[tokio::test]
    async fn a_verified_item_stays_registered_until_the_list_moves_on() {
        use crate::bot::restart_gate::{RestartGate, Work};
        use crate::cron::worklist::{ItemStatus, WorkItem, WorklistEnv};
        let dir = tempfile::tempdir().unwrap();
        let gate = RestartGate::new(dir.path().join("restart"));
        let sched = Arc::new(tier_test_scheduler(dir.path()).with_restart_gate(gate.clone()));
        let job = heavy_job(dir.path());
        let env = SchedulerWorklistEnv {
            sched,
            job: job.clone(),
            agent: lane_agent(dir.path(), "總管"),
            verify_dir: dir.path().to_path_buf(),
            limit: crate::bot::job_limit::DEFAULT,
            trigger: RunTrigger::Scheduled,
            handoff: std::sync::Mutex::new(None),
        };
        let item = WorkItem {
            id: "1".into(),
            title: "a".into(),
            spec: "s".into(),
            tier: None,
            verify: "exit 0".into(),
            status: ItemStatus::Todo,
            attempts: 0,
            pr: None,
            notes: vec![],
        };
        assert_eq!(env.verify(&item).await.exit, Some(0));
        assert!(
            matches!(gate.work().as_slice(), [(Work::Worklist(n), _)] if *n == job.name),
            "verified but not yet saved as done: still registered, got {:?}",
            gate.work()
        );
        env.release_handoff();
        assert!(gate.work().is_empty(), "the list moved on → released");
        assert_eq!(env.verify(&item).await.exit, Some(0));
        assert_eq!(gate.work().len(), 1);
        drop(env);
        assert!(gate.work().is_empty(), "the run ended → released");
    }

    #[test]
    fn a_job_in_flight_is_skipped_when_picking() {
        let store = store_with(vec![CronJob {
            id: None,
            name: "a".into(),
            schedule: Schedule::OnceAt("2026-05-16T04:00:00+00:00".into()),
            agent: "總管".into(),
            prompt: "x".into(),
            ..heavy_job(tempfile::tempdir().unwrap().path())
        }]);
        let now = iso("2026-05-16T05:00:00Z");
        assert!(next_due_job(&store, now).0.is_some(), "precondition: due");
        let flying: std::collections::HashSet<String> = ["a".to_string()].into();
        let (job, sleep) = next_due_job_skipping(&store, now, &flying, &Default::default());
        assert!(job.is_none(), "飛行中的不可再挑");
        assert!(sleep > Duration::ZERO, "不可空轉");
    }

    /// The low-space check must measure the data directory, not `<data>/cron`.
    #[test]
    fn the_nightly_space_check_measures_the_data_directory() {
        let src = include_str!("scheduler.rs");
        let body = src.split(&["#[cfg(", "test)]"].concat()).next().unwrap();
        let at = body.find("async fn fire_maintenance(").expect("maintenance firing");
        // Comment lines are dropped so a commented-out original cannot pass.
        let fire: String = body[at..]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let call = fire.find("run_maintenance(").expect("nightly run call");
        let args = &fire[call..call + fire[call..].find(".await").expect("awaited")];
        assert!(
            args.contains(&["&data", "_dir,"].concat()) && !args.contains(&["&cron", "_root,"].concat()),
            "pass the data directory to the space check:\n{args}"
        );
        let assign = fire[..call]
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with(&["let data", "_dir ="].concat()))
            .expect("data_dir is assigned before the call");
        assert!(
            assign.contains(&["cron_root", ".parent()"].concat()),
            "the data directory is the cron root's parent:\n{assign}"
        );
    }

    // ── wait=：依賴沒好就延五分鐘，由 kage 判斷、不叫模型 ──────────────

    /// Counts model calls, so a held job can be shown to wake nobody.
    struct CountingDispatcher(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl AgentDispatcher for CountingDispatcher {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
        ) -> Result<crate::bot::dispatcher::AgentResponse, crate::bot::dispatcher::DispatchError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::bot::dispatcher::AgentResponse { text: "好".into(), actual_model: None })
        }
    }

    /// A scheduler holding one self-booked one-off for 寫手, due a minute ago,
    /// with these `wait=` conditions.
    fn waiting_scheduler(
        dir: &std::path::Path,
        wait: Vec<crate::cron::ready::WaitCond>,
    ) -> (Arc<CronScheduler>, Arc<CountingDispatcher>) {
        let mut store = CronStore::load(dir).unwrap();
        let req = crate::bot::self_schedule::SelfScheduleRequest {
            at: Utc::now() - chrono::Duration::minutes(1),
            instruction: "接著做下一段".into(),
            notify_only: false,
            link_code: None,
            linked: None,
            cancel: None,
            picks: Vec::new(),
            tier: None,
            same_model: false,
            limit_minutes: None,
            wait,
        };
        store.add_self_scheduled("寫手", &req).unwrap();
        let counting = Arc::new(CountingDispatcher(Default::default()));
        let bot = teloxide::Bot::new("123:isolated-test").set_api_url("http://127.0.0.1:9".parse().unwrap());
        let agent = LoadedAgent {
            handle: crate::agents::AgentHandle { name: "寫手".into(), repo_path: dir.to_path_buf() },
            boundary: Default::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        };
        let sched = Arc::new(CronScheduler::new(
            store,
            counting.clone(),
            Arc::new(crate::audit::FileAuditWriter::new(dir.join("audit")).unwrap()),
            vec![agent],
            crate::bot::outbound::Tg::new(bot),
            0,
        ));
        (sched, counting)
    }

    fn once_at_of(job: &CronJob) -> chrono::DateTime<Utc> {
        match &job.schedule {
            Schedule::OnceAt(s) => crate::cron::parse_once_at(s).unwrap(),
            other => panic!("not a one-off: {other:?}"),
        }
    }

    /// 呼叫點：真的跑排程迴圈，到期但條件不成立的排程要被往後延、不開回合。
    #[tokio::test]
    async fn the_loop_moves_a_due_job_with_an_unmet_wait_five_minutes_later_and_wakes_no_model() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not-yet").to_string_lossy().into_owned();
        let (sched, counting) = waiting_scheduler(dir.path(), vec![crate::cron::ready::WaitCond::File(missing)]);
        let before = Utc::now();
        let task = tokio::spawn(sched.clone().run());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let moved_to = loop {
            {
                let g = sched.store.lock().await;
                let at = once_at_of(&g.jobs[0]);
                if at > before + chrono::Duration::minutes(4) {
                    break at;
                }
            }
            assert!(std::time::Instant::now() < deadline, "到期但條件不成立的排程沒有被往後延");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        task.abort();
        assert!(moved_to <= Utc::now() + chrono::Duration::minutes(5), "延 5 分鐘，不是更久");
        assert_eq!(counting.0.load(std::sync::atomic::Ordering::SeqCst), 0, "條件不成立不叫模型");
        let g = sched.store.lock().await;
        let job = &g.jobs[0];
        assert!(job.enabled && job.fired_at.is_none(), "沒有觸發、沒有退休");
        assert!(!g.state.last_run.contains_key(&job.name), "沒有開回合");
        assert!(sched.lanes.flying().is_empty(), "沒有登記成飛行中");
        let disk = CronStore::load(dir.path()).unwrap();
        assert_eq!(once_at_of(&disk.jobs[0]), once_at_of(job), "延後的時間要寫回 schedule.yaml");
        let reason = &g.state.waiting.get(&job.name).expect("記下這個排程正在等").reason;
        assert!(reason.contains("not-yet") && reason.contains("出現"), "用白話記下在等哪個檔案：{reason}");
    }

    #[tokio::test]
    async fn a_met_wait_or_no_wait_is_not_held() {
        let dir = tempfile::tempdir().unwrap();
        let done = dir.path().join("done");
        std::fs::write(&done, "ok").unwrap();
        let (sched, _) = waiting_scheduler(
            dir.path(),
            vec![crate::cron::ready::WaitCond::File(done.to_string_lossy().into_owned())],
        );
        let job = sched.store.lock().await.jobs[0].clone();
        assert!(!sched.hold_until_ready(&job, Utc::now()).await, "條件成立就照常開");
        assert_eq!(once_at_of(&sched.store.lock().await.jobs[0]), once_at_of(&job), "沒有被延");

        let dir = tempfile::tempdir().unwrap();
        let (sched, _) = waiting_scheduler(dir.path(), Vec::new());
        let job = sched.store.lock().await.jobs[0].clone();
        assert!(!sched.hold_until_ready(&job, Utc::now()).await, "沒有 wait= 的照舊");
    }

    #[tokio::test]
    async fn a_skip_for_today_is_honoured_before_a_hold_moves_the_job_past_midnight() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not-yet").to_string_lossy().into_owned();
        let (sched, _) = waiting_scheduler(dir.path(), vec![crate::cron::ready::WaitCond::File(missing)]);
        let job = sched.store.lock().await.jobs[0].clone();
        let root = sched.store.lock().await.root.clone();
        let today = Utc::now().with_timezone(&crate::cron::taipei_offset()).date_naive();
        let mut pauses = crate::cron::pauses::PauseStore::load(&root).unwrap();
        pauses
            .add_pause(crate::cron::pauses::PauseEntry {
                job_id: job.id.unwrap(),
                date: today,
                reason: None,
                created_by: None,
            })
            .unwrap();
        assert!(
            !sched.hold_until_ready(&job, Utc::now()).await,
            "今天按了跳過：交給觸發那條路把跳過用掉（不叫模型），不能延到隔天讓跳過失效"
        );
        assert_eq!(once_at_of(&sched.store.lock().await.jobs[0]), once_at_of(&job), "沒有被延");
    }

    /// A job that came due just before midnight and waited in its lane until
    /// just after: the skip booked for the day it came due still applies.
    #[tokio::test]
    async fn a_skip_is_keyed_on_the_day_the_job_came_due_not_the_day_its_lane_freed() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, counting) = waiting_scheduler(dir.path(), Vec::new());
        let job = sched.store.lock().await.jobs[0].clone();
        let root = sched.store.lock().await.root.clone();
        let tw = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        let due = tw("2030-03-04T23:59:00+08:00");
        let started = tw("2030-03-05T00:01:00+08:00");
        let due_day = due.with_timezone(&crate::cron::taipei_offset()).date_naive();
        let mut pauses = crate::cron::pauses::PauseStore::load(&root).unwrap();
        pauses
            .add_pause(crate::cron::pauses::PauseEntry {
                job_id: job.id.unwrap(),
                date: due_day,
                reason: None,
                created_by: None,
            })
            .unwrap();
        sched.fire_traced(&job, started, due, RunTrigger::Scheduled).await;
        assert_eq!(counting.0.load(std::sync::atomic::Ordering::SeqCst), 0, "到期那天按了跳過＝不叫模型");
        let after = crate::cron::pauses::PauseStore::load(&root).unwrap();
        assert!(after.file.pauses.is_empty(), "跳過要被用掉");
        let spent = after.file.consumed.first().expect("記一筆已用掉");
        assert_eq!(spent.date, due_day);
        assert_eq!(spent.skipped_at, started.with_timezone(&crate::cron::taipei_offset()), "用掉的時間記實際那一刻");
    }

    /// Call site: the due time is taken before the lane queue, and that is
    /// what reaches the skip check.
    #[test]
    fn spawn_fire_takes_the_due_time_before_queueing_and_the_skip_check_uses_it() {
        let body = non_test_src();
        let launch = fn_body(body, "launch_due");
        assert_eq!(launch.matches("Utc::now()").count(), 1, "到期時間只取一次");
        let due = launch
            .find("let due = super::ready::due_time(&job.schedule, Utc::now())")
            .expect("launch_due 要記到期時間（一次性排程用原定時間）");
        let hold = launch.find("self.hold_until_ready(&job, due)").expect("條件檢查要用同一個到期時間");
        let spawn = launch.find(&["self.", "spawn_fire(job, due, trigger)"].concat()).expect("觸發要用同一個到期時間");
        assert!(due < hold && hold < spawn);
        let held = fn_body(body, "hold_until_ready");
        assert!(
            held.contains("let today = due.with_timezone(&super::taipei_offset()).date_naive();"),
            "條件檢查看的跳過要用到期那天"
        );
        let spawn = fn_body(body, "spawn_fire");
        assert!(!spawn.contains("Utc::now()"), "spawn_fire 不可另取時間（排完跑道再取就跨日了）");
        assert!(!spawn.contains("let due"), "到期時間不可在 spawn_fire 裡重新綁定");
        assert!(spawn.contains(&["me.", "fire(&job, due, trigger)"].concat()), "要把到期時間傳下去");
        let fire = fn_body(body, "fire(");
        assert!(fire.contains(&["self.", "fire_traced(job, started, due, trigger)"].concat()), "fire 要把到期時間交給 fire_traced");
        let traced = fn_body(body, "fire_traced");
        assert!(
            traced.contains("due.with_timezone(&taipei_offset()).date_naive()"),
            "跳過要用到期那天查"
        );
    }

    /// The readiness check reads the skip list on the due day it was handed,
    /// not on a later clock reading.
    #[tokio::test]
    async fn the_readiness_check_reads_the_skip_on_the_due_day_it_was_handed() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not-yet").to_string_lossy().into_owned();
        let (sched, counting) = waiting_scheduler(dir.path(), vec![crate::cron::ready::WaitCond::File(missing)]);
        let job = sched.store.lock().await.jobs[0].clone();
        let root = sched.store.lock().await.root.clone();
        let due = Utc::now() - chrono::Duration::days(1);
        let mut pauses = crate::cron::pauses::PauseStore::load(&root).unwrap();
        pauses
            .add_pause(crate::cron::pauses::PauseEntry {
                job_id: job.id.unwrap(),
                date: due.with_timezone(&crate::cron::taipei_offset()).date_naive(),
                reason: None,
                created_by: None,
            })
            .unwrap();
        assert!(!sched.hold_until_ready(&job, due).await, "到期那天有跳過：交給觸發路徑用掉");
        assert_eq!(once_at_of(&sched.store.lock().await.jobs[0]), once_at_of(&job), "沒有被延");
        assert_eq!(counting.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// Only a skip of this job on its due day lets a held job go ahead. A skip
    /// of another job today, or of this job on another day, must not let it
    /// past an unmet `wait=`.
    #[tokio::test]
    async fn only_this_jobs_skip_on_its_due_day_releases_a_held_job() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not-yet").to_string_lossy().into_owned();
        let (sched, counting) = waiting_scheduler(dir.path(), vec![crate::cron::ready::WaitCond::File(missing)]);
        let job = sched.store.lock().await.jobs[0].clone();
        let root = sched.store.lock().await.root.clone();
        let due = Utc::now();
        let today = due.with_timezone(&crate::cron::taipei_offset()).date_naive();
        let id = job.id.unwrap();
        let mut pauses = crate::cron::pauses::PauseStore::load(&root).unwrap();
        for (job_id, date) in [(id + 1, today), (id, today.succ_opt().unwrap())] {
            pauses
                .add_pause(crate::cron::pauses::PauseEntry { job_id, date, reason: None, created_by: None })
                .unwrap();
        }
        assert!(
            sched.hold_until_ready(&job, due).await,
            "another job's skip today and this job's skip tomorrow: the unmet wait= still holds it"
        );
        assert_eq!(counting.0.load(std::sync::atomic::Ordering::SeqCst), 0, "no model turn");
    }

    #[tokio::test]
    async fn a_job_cancelled_while_it_waited_is_not_released() {
        let dir = tempfile::tempdir().unwrap();
        let done = dir.path().join("done");
        std::fs::write(&done, "ok").unwrap();
        let (sched, _) = waiting_scheduler(
            dir.path(),
            vec![crate::cron::ready::WaitCond::File(done.to_string_lossy().into_owned())],
        );
        let picked = sched.store.lock().await.jobs[0].clone();
        sched.store.lock().await.jobs[0].enabled = false;
        assert!(sched.hold_until_ready(&picked, Utc::now()).await, "條件成立，但這段時間被停用了＝不放行");
        sched.store.lock().await.jobs.clear();
        assert!(sched.hold_until_ready(&picked, Utc::now()).await, "被取消了＝不放行");
    }

    #[tokio::test]
    async fn idle_waits_for_a_persons_turn_and_for_a_scheduled_turn_of_that_agent() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, counting) = waiting_scheduler(dir.path(), vec![crate::cron::ready::WaitCond::Idle("讀者".into())]);
        let registry = crate::bot::in_flight::InFlightRegistry::new();
        let sched = Arc::new(
            Arc::try_unwrap(sched).ok().expect("only owner").with_turn_registry(registry.clone()),
        );
        let job = sched.store.lock().await.jobs[0].clone();
        assert!(!sched.hold_until_ready(&job, Utc::now()).await, "讀者沒在忙");

        let ticket = registry.start("讀者", "owner").await;
        assert!(sched.hold_until_ready(&job, Utc::now()).await, "有人正在跟讀者對話");
        drop(ticket);
        tokio::task::yield_now().await;
        let job = sched.store.lock().await.jobs[0].clone();
        assert!(!sched.hold_until_ready(&job, Utc::now()).await, "對話結束就成立");

        let flight = sched.lanes.take_off("讀者-早報", None, "讀者", "早報").unwrap();
        assert!(sched.hold_until_ready(&job, Utc::now()).await, "讀者有排程回合在飛");
        drop(flight);
        let job = sched.store.lock().await.jobs[0].clone();
        assert!(!sched.hold_until_ready(&job, Utc::now()).await);
        assert_eq!(counting.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn job_waits_until_that_job_has_fired_and_ended() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, _) = waiting_scheduler(dir.path(), Vec::new());
        let first_id = sched.store.lock().await.jobs[0].id.unwrap();
        {
            let mut g = sched.store.lock().await;
            let req = crate::bot::self_schedule::SelfScheduleRequest {
                at: Utc::now() - chrono::Duration::minutes(1),
                instruction: "第二段".into(),
                notify_only: false,
                link_code: None,
                linked: None,
                cancel: None,
                picks: Vec::new(),
                tier: None,
                same_model: false,
                limit_minutes: None,
                wait: vec![crate::cron::ready::WaitCond::Job(first_id)],
            };
            g.add_self_scheduled("寫手", &req).unwrap();
        }
        let second = sched.store.lock().await.jobs[1].clone();
        assert!(sched.hold_until_ready(&second, Utc::now()).await, "第一段還沒跑");
        let first_name = sched.store.lock().await.jobs[0].name.clone();
        // A fixed stamp would be swept into the archive by retire_once once it
        // is 7 days old, and jobs[1] below would be gone.
        let fired = Utc::now().with_timezone(&crate::cron::taipei_offset()).to_rfc3339();
        sched.store.lock().await.retire_once(&first_name, fired).unwrap();
        let second = sched.store.lock().await.jobs[1].clone();
        assert!(!sched.hold_until_ready(&second, Utc::now()).await, "第一段跑完就成立");
    }

    /// 呼叫點：檢查時手上拿的是舊時間，這段時間操作者把它手改到明天——不能被
    /// 改回 5 分鐘後。
    #[tokio::test]
    async fn a_hold_does_not_undo_a_hand_retime() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, _) = waiting_scheduler(dir.path(), vec![crate::cron::ready::WaitCond::File("/nonexistent/k1-retime".into())]);
        let copy = sched.store.lock().await.jobs[0].clone();
        let Schedule::OnceAt(old) = &copy.schedule else { panic!("一次性的") };
        let file = dir.path().join("cron").join("schedule.yaml");
        let raw = std::fs::read_to_string(&file).unwrap();
        assert!(raw.contains(old.as_str()), "{raw}");
        let tomorrow = (Utc::now() + chrono::Duration::days(1))
            .with_timezone(&crate::cron::taipei_offset())
            .format("%Y-%m-%dT%H:%M")
            .to_string();
        std::fs::write(&file, raw.replace(old.as_str(), &tomorrow)).unwrap();
        assert!(sched.hold_until_ready(&copy, Utc::now()).await, "條件沒好，不觸發");
        let g = sched.store.lock().await;
        let Schedule::OnceAt(at) = &g.jobs[0].schedule else { panic!() };
        assert_eq!(at, &tomorrow, "操作者改的時間留著");
    }

    /// 呼叫點（第 3 輪 ④）：條件成立、要放行的那一刻，操作者剛把同一則排程手改到
    /// 明天——放行前要重讀 schedule.yaml 核對，不能用手上的舊副本開回合。
    #[tokio::test]
    async fn a_ready_job_re_timed_by_hand_just_before_release_is_not_fired() {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        std::fs::write(&ready, "ok").unwrap();
        let (sched, _) = waiting_scheduler(
            dir.path(),
            vec![crate::cron::ready::WaitCond::File(ready.to_string_lossy().into_owned())],
        );
        let copy = sched.store.lock().await.jobs[0].clone();
        let Schedule::OnceAt(old) = &copy.schedule else { panic!("一次性的") };
        let file = dir.path().join("cron").join("schedule.yaml");
        let raw = std::fs::read_to_string(&file).unwrap();
        let tomorrow = (Utc::now() + chrono::Duration::days(1))
            .with_timezone(&crate::cron::taipei_offset())
            .format("%Y-%m-%dT%H:%M")
            .to_string();
        std::fs::write(&file, raw.replace(old.as_str(), &tomorrow)).unwrap();
        assert!(sched.hold_until_ready(&copy, Utc::now()).await, "手改到明天＝不放行");
        let g = sched.store.lock().await;
        let Schedule::OnceAt(at) = &g.jobs[0].schedule else { panic!() };
        assert_eq!(at, &tomorrow, "操作者改的時間留著");
    }

    /// 呼叫點（第 3 輪 ②）：一次性排程被「跳過」用掉之後要標成已觸發，下一圈
    /// 才不會再挑到它、條件一成立又照跑。
    #[tokio::test]
    async fn a_one_off_that_was_skipped_is_marked_fired_so_the_loop_does_not_pick_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, counting) = waiting_scheduler(dir.path(), Vec::new());
        let job = sched.store.lock().await.jobs[0].clone();
        let root = sched.store.lock().await.root.clone();
        let now = Utc::now();
        let mut pauses = crate::cron::pauses::PauseStore::load(&root).unwrap();
        pauses
            .add_pause(crate::cron::pauses::PauseEntry {
                job_id: job.id.unwrap(),
                date: now.with_timezone(&crate::cron::taipei_offset()).date_naive(),
                reason: None,
                created_by: None,
            })
            .unwrap();
        sched.fire_traced(&job, now, now, RunTrigger::Scheduled).await;
        assert_eq!(counting.0.load(std::sync::atomic::Ordering::SeqCst), 0, "跳過＝不叫模型");
        let g = sched.store.lock().await;
        assert!(g.jobs[0].fired_at.is_some(), "跳過用掉了這一次，要蓋已觸發");
        assert!(!g.jobs[0].enabled, "已觸發的一次性排程要停用");
        drop(g);
        let traced = fn_body(non_test_src(), "fire_traced");
        let retire = traced.find("self.retire_once_job(job, started)").expect("跳過分支要蓋已觸發");
        let notice = traced.find("self.fire_paused(job, id, &entry, started)").expect("跳過通知");
        assert!(retire < notice, "先蓋已觸發、再發跳過通知（通知等 Telegram 時不能被中斷成重跑）");
    }

    /// 呼叫點（第 3 輪 ③）：服務停機、隔天才補跑時，跳過要用原定到期日去查，
    /// 不是補跑當下的日期。
    #[tokio::test]
    async fn a_one_off_picked_up_late_spends_the_skip_of_its_own_due_day() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not-yet").to_string_lossy().into_owned();
        let (sched, counting) = waiting_scheduler(dir.path(), vec![crate::cron::ready::WaitCond::File(missing)]);
        let yesterday = (Utc::now() - chrono::Duration::days(1)).with_timezone(&crate::cron::taipei_offset());
        let at = yesterday.format("%Y-%m-%dT23:59").to_string();
        let root = {
            let mut g = sched.store.lock().await;
            g.jobs[0].schedule = Schedule::OnceAt(at);
            g.save_jobs().unwrap();
            g.root.clone()
        };
        let job = sched.store.lock().await.jobs[0].clone();
        let mut pauses = crate::cron::pauses::PauseStore::load(&root).unwrap();
        pauses
            .add_pause(crate::cron::pauses::PauseEntry {
                job_id: job.id.unwrap(),
                date: yesterday.date_naive(),
                reason: None,
                created_by: None,
            })
            .unwrap();
        sched.launch_due(job, RunTrigger::Scheduled).await;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let left = crate::cron::pauses::PauseStore::load(&root).unwrap().file.pauses.len();
            if left == 0 || std::time::Instant::now() > deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            crate::cron::pauses::PauseStore::load(&root).unwrap().file.pauses.is_empty(),
            "原定那天的跳過要被用掉"
        );
        assert_eq!(counting.0.load(std::sync::atomic::Ordering::SeqCst), 0, "不叫模型");
    }

    /// 呼叫點：等的號碼是週期性排程（手改 schedule.yaml 才寫得上去），它開始過、
    /// 記了 last_run 也不算跑完——放行前用的就是這個判斷。
    #[tokio::test]
    async fn a_recurring_dependency_that_has_run_still_holds() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, _) = waiting_scheduler(dir.path(), Vec::new());
        let mut waiting = sched.store.lock().await.jobs[0].clone();
        {
            let mut g = sched.store.lock().await;
            let mut morning = g.jobs[0].clone();
            morning.name = "morning".into();
            morning.id = Some(900);
            morning.schedule = Schedule::DailyAt("08:00".into());
            g.jobs.push(morning);
            g.save_jobs().unwrap();
            g.state.last_run.insert("morning".into(), Utc::now() - chrono::Duration::hours(1));
        }
        waiting.wait = vec![crate::cron::ready::WaitCond::Job(900)];
        sched.store.lock().await.jobs[0].wait = waiting.wait.clone();
        assert!(sched.hold_until_ready(&waiting, Utc::now()).await, "週期性的開始過、沒在飛，也不能當成跑完");
    }

    /// 呼叫點（第 4 輪 ①）：#12 被「跳過」（沒做事）後，等 #12 的 #13 不能被放行。
    #[tokio::test]
    async fn a_dependent_is_not_released_by_a_skipped_one_off() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, counting) = waiting_scheduler(dir.path(), Vec::new());
        let first = sched.store.lock().await.jobs[0].clone();
        let root = sched.store.lock().await.root.clone();
        let now = Utc::now();
        let mut pauses = crate::cron::pauses::PauseStore::load(&root).unwrap();
        pauses
            .add_pause(crate::cron::pauses::PauseEntry {
                job_id: first.id.unwrap(),
                date: now.with_timezone(&crate::cron::taipei_offset()).date_naive(),
                reason: None,
                created_by: None,
            })
            .unwrap();
        {
            let mut g = sched.store.lock().await;
            let req = crate::bot::self_schedule::SelfScheduleRequest {
                at: now - chrono::Duration::minutes(1),
                instruction: "第二段".into(),
                notify_only: false,
                link_code: None,
                linked: None,
                cancel: None,
                picks: Vec::new(),
                tier: None,
                same_model: false,
                limit_minutes: None,
                wait: vec![crate::cron::ready::WaitCond::Job(first.id.unwrap())],
            };
            g.add_self_scheduled("寫手", &req).unwrap();
        }
        sched.fire_traced(&first, now, now, RunTrigger::Scheduled).await;
        assert!(sched.store.lock().await.jobs[0].fired_at.is_some(), "被跳過的蓋了已觸發（迴圈才不會再挑到）");
        let second = sched.store.lock().await.jobs[1].clone();
        assert!(sched.hold_until_ready(&second, now).await, "#12 被跳過沒做事，依賴它的不能放行");
        assert_eq!(counting.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        let body = strip_comment_lines(fn_body(non_test_src(), "fire_traced"));
        let skip = body.find(&["mark_", "skipped("].concat()).expect("跳過分支要記下它是被跳過的");
        let retire = body.find("self.retire_once_job(job, started)").expect("跳過分支要蓋已觸發");
        assert!(skip < retire, "先記跳過、再蓋已觸發");
    }

    /// 呼叫點（第 4 輪 ②）：挑出排程之後、放行之前，操作者補上一個還沒成立的
    /// wait=——放行前要用重讀後的那份檢查條件，不是手上舊副本的空條件。
    #[tokio::test]
    async fn a_wait_added_by_hand_just_before_release_still_holds_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, counting) = waiting_scheduler(dir.path(), Vec::new());
        let copy = sched.store.lock().await.jobs[0].clone();
        assert!(copy.wait.is_empty());
        {
            let mut g = sched.store.lock().await;
            g.jobs[0].wait = vec![crate::cron::ready::WaitCond::File("/nonexistent/k1-added-by-hand".into())];
            g.save_jobs().unwrap();
        }
        assert!(sched.hold_until_ready(&copy, Utc::now()).await, "新補上的條件沒成立，不能放行");
        assert_eq!(counting.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        // …and the other way: a condition taken off by hand no longer holds.
        {
            let mut g = sched.store.lock().await;
            g.jobs[0].wait = Vec::new();
            g.save_jobs().unwrap();
        }
        let mut stale = sched.store.lock().await.jobs[0].clone();
        stale.wait = vec![crate::cron::ready::WaitCond::File("/nonexistent/k1-removed-by-hand".into())];
        assert!(!sched.hold_until_ready(&stale, Utc::now()).await, "手改拿掉的條件不再擋");
    }

    /// 呼叫點（第 4 輪 ③）：工作清單在背景一項一項叫模型，啟動用的飛行紀錄早就
    /// 除名了；`wait=idle:<那個 agent>` 要看得到還在跑的清單。
    #[tokio::test]
    async fn idle_sees_a_work_list_still_running_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, _) = waiting_scheduler(dir.path(), vec![crate::cron::ready::WaitCond::Idle("讀者".into())]);
        {
            let mut g = sched.store.lock().await;
            let mut list = g.jobs[0].clone();
            list.name = "夜班清單".into();
            list.id = Some(902);
            list.agent = "讀者".into();
            list.enabled = false;
            list.fired_at = Some(Utc::now().with_timezone(&crate::cron::taipei_offset()).to_rfc3339());
            g.jobs.push(list);
            g.save_jobs().unwrap();
        }
        let job = sched.store.lock().await.jobs[0].clone();
        assert!(!sched.hold_until_ready(&job, Utc::now()).await, "清單沒在跑，讀者閒著");
        sched.running_worklists.lock().unwrap().insert("夜班清單".into(), None);
        let job = sched.store.lock().await.jobs[0].clone();
        assert!(sched.hold_until_ready(&job, Utc::now()).await, "讀者的清單還在背景跑");
        sched.running_worklists.lock().unwrap().remove("夜班清單");
        let job = sched.store.lock().await.jobs[0].clone();
        assert!(!sched.hold_until_ready(&job, Utc::now()).await, "清單跑完就閒了");
    }

    /// 呼叫點（第 4 輪 ④）：通知還沒送出去之前不能先標成「已通知」。送不出去
    /// （這裡是找不到那個 agent）下一次檢查要再試。
    #[tokio::test]
    async fn the_long_wait_notice_is_marked_sent_only_after_it_went_out() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, _) = waiting_scheduler(dir.path(), vec![crate::cron::ready::WaitCond::File("/nonexistent/k1-notice".into())]);
        let name = {
            let mut g = sched.store.lock().await;
            g.jobs[0].agent = "不存在的人".into();
            g.save_jobs().unwrap();
            let name = g.jobs[0].name.clone();
            g.state.waiting.insert(
                name.clone(),
                crate::cron::WaitRecord {
                    since: Utc::now() - crate::cron::ready::WAIT_NOTICE_AFTER - chrono::Duration::minutes(1),
                    noticed: false,
                    reason: String::new(),
                },
            );
            name
        };
        let job = sched.store.lock().await.jobs[0].clone();
        assert!(sched.hold_until_ready(&job, Utc::now()).await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !sched.store.lock().await.state.waiting[&name].noticed,
            "通知沒送出去（找不到 agent），不能標成已通知"
        );
        let body = strip_comment_lines(fn_body(non_test_src(), "hold_until_ready"));
        let post = body.find(".try_post_notice(&agent").expect("送通知");
        let mark = body.find(".mark_noticed(").expect("送出之後要標已通知");
        assert!(post < mark, "先送、再標");
    }

    /// Its answer decides whether the long-wait notice is marked sent: a known
    /// agent gets the text handed to the sender (`true`, not repeated); an
    /// unknown one gets nothing (`false`, tried again at the next check).
    #[tokio::test]
    async fn try_post_notice_says_whether_the_agent_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, _) = waiting_scheduler(dir.path(), Vec::new());
        assert!(sched.try_post_notice("寫手", "notice").await, "known agent: handed to the sender");
        assert!(!sched.try_post_notice("不存在的人", "notice").await, "unknown agent: nothing posted");
    }

    /// For a caller that posts its notice again itself until it is on screen:
    /// a send Telegram did not take is `false` and puts nothing in the retry
    /// queue (a copy there would arrive on top of the caller's next attempt).
    /// The older check counts the same failure as sent and leaves the queue
    /// to deliver it.
    #[tokio::test]
    async fn post_notice_delivered_is_true_only_once_telegram_took_the_text() {
        use crate::bot::action_cards::tests::{request, respond};
        let dir = tempfile::tempdir().unwrap();
        // The retry queue is process-wide and set once; whichever test sets
        // it first, the entries of this one are told apart by their text.
        crate::bot::tg_outbox::install_global(&std::env::temp_dir().join(format!("kage-park-test-{}", std::process::id())));
        let outbox = crate::bot::tg_outbox::global().expect("installed");
        let queued = |needle: &str| -> Vec<String> {
            outbox.pending().into_iter().filter(|(_, e)| e.text.contains(needle)).map(|(id, _)| id).collect()
        };
        // A chat of its own: the send quota is counted per chat.
        let chat: i64 = -100_457_001;

        // Nobody answers.
        let (mut down, _) = limit_scheduler(dir.path(), "", 7, NO_TELEGRAM);
        Arc::get_mut(&mut down).unwrap().owner_chat_id = chat;
        let own = format!("delivered-check {} caller repeats", std::process::id());
        assert!(!down.post_notice_delivered("寫手", &own).await, "a send that failed is not delivered");
        assert!(queued(&own).is_empty(), "the caller posts it again itself; nothing is queued");
        assert!(!down.post_notice_delivered("不存在的人", &own).await, "unknown agent");
        let shared = format!("delivered-check {} queue repeats", std::process::id());
        assert!(down.post_notice_checked("寫手", &shared).await, "the older check counts a queued send as sent");
        let ids = queued(&shared);
        assert_eq!(ids.len(), 1, "and its copy is left to the retry queue");
        for id in ids {
            outbox.clear(&id);
        }

        // Telegram answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let telegram = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, sent) = request(&listener).await;
            let message = r#"{"ok":true,"result":{"message_id":41,"date":1,"chat":{"id":-100,"type":"supergroup","title":"t"},"text":"n"}}"#;
            respond(stream, message).await;
            sent
        });
        let (mut up, _) = limit_scheduler(dir.path(), "", 7, &telegram);
        Arc::get_mut(&mut up).unwrap().owner_chat_id = chat;
        assert!(up.post_notice_delivered("寫手", "on screen now").await);
        let sent = time::timeout(Duration::from_secs(5), server).await.expect("one message").unwrap();
        assert_eq!(sent["message_thread_id"], 7, "{sent}");
        assert_eq!(sent["chat_id"], chat, "{sent}");
        assert!(sent["text"].as_str().unwrap().contains("on screen now"), "{sent}");
    }

    #[tokio::test]
    async fn a_recurring_job_with_wait_is_not_held() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, _) = waiting_scheduler(dir.path(), Vec::new());
        let mut job = sched.store.lock().await.jobs[0].clone();
        job.schedule = Schedule::DailyAt("08:00".into());
        job.wait = vec![crate::cron::ready::WaitCond::File("/nonexistent/k1-wait".into())];
        assert!(!sched.hold_until_ready(&job, Utc::now()).await, "週期性的不能延，照常跑");
    }

    fn gated(sched: Arc<CronScheduler>, proc_root: &std::path::Path) -> Arc<CronScheduler> {
        Arc::new(Arc::try_unwrap(sched).ok().expect("only owner").with_capacity_gate(proc_root))
    }

    /// 呼叫點：真的跑排程迴圈，機器太忙時到期的一次性回合要往後延、不叫模型。
    #[tokio::test]
    async fn the_loop_moves_a_due_one_off_while_the_machine_is_busy_and_wakes_no_model() {
        let dir = tempfile::tempdir().unwrap();
        let proc_root = dir.path().join("proc");
        crate::cron::ready::tests::fake_proc(&proc_root, crate::cron::ready::MAX_CPU_SOME_AVG60 + 5.0, 0.0, 8_000_000);
        let (sched, counting) = waiting_scheduler(dir.path(), Vec::new());
        let sched = gated(sched, &proc_root);
        let before = Utc::now();
        let task = tokio::spawn(sched.clone().run());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if once_at_of(&sched.store.lock().await.jobs[0]) > before + chrono::Duration::minutes(4) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "機器太忙但排程沒有被往後延");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        task.abort();
        assert_eq!(counting.0.load(std::sync::atomic::Ordering::SeqCst), 0, "太忙不叫模型");
        let g = sched.store.lock().await;
        assert!(g.jobs[0].fired_at.is_none() && !g.state.last_run.contains_key(&g.jobs[0].name));
        assert!(g.state.waiting.contains_key(&g.jobs[0].name), "記下從什麼時候開始等");
    }

    #[tokio::test]
    async fn the_capacity_gate_checks_each_limit_and_lets_a_quiet_machine_through() {
        let dir = tempfile::tempdir().unwrap();
        let proc_root = dir.path().join("proc");
        let (sched, _) = waiting_scheduler(dir.path(), Vec::new());
        let sched = gated(sched, &proc_root);
        let job = sched.store.lock().await.jobs[0].clone();
        use crate::cron::ready::{MAX_CPU_SOME_AVG60 as C, MAX_MEMORY_SOME_AVG60 as M, MIN_MEM_AVAILABLE_KB as A};
        for (cpu, mem, avail, busy, what) in [
            (0.5, 0.0, 8_000_000, false, "閒的機器照常開"),
            (C, 0.0, 8_000_000, true, "CPU 壓力到上限"),
            (0.5, M, 8_000_000, true, "記憶體壓力到上限"),
            (0.5, 0.0, A - 1, true, "可用記憶體不夠"),
            (0.5, 0.0, A, false, "恢復了就照常開"),
        ] {
            crate::cron::ready::tests::fake_proc(&proc_root, cpu, mem, avail);
            let job = CronJob { schedule: sched.store.lock().await.jobs[0].schedule.clone(), ..job.clone() };
            assert_eq!(sched.hold_until_ready(&job, Utc::now()).await, busy, "{what}");
        }
        assert!(sched.store.lock().await.state.waiting.is_empty(), "最後一次放行就清掉等待紀錄");
    }

    #[tokio::test]
    async fn the_capacity_gate_counts_scheduled_model_turns_in_flight_but_not_say() {
        let dir = tempfile::tempdir().unwrap();
        let proc_root = dir.path().join("proc");
        crate::cron::ready::tests::fake_proc(&proc_root, 0.5, 0.0, 8_000_000);
        let (sched, _) = waiting_scheduler(dir.path(), Vec::new());
        let sched = gated(sched, &proc_root);
        let names: Vec<String> = {
            let mut g = sched.store.lock().await;
            for (text, say) in [("a", false), ("b", false), ("c", true)] {
                let req = crate::bot::self_schedule::SelfScheduleRequest {
                    at: Utc::now() + chrono::Duration::hours(1),
                    instruction: text.into(),
                    notify_only: say,
                    link_code: None,
                    linked: None,
                    cancel: None,
                    picks: Vec::new(),
                    tier: None,
                    same_model: false,
                    limit_minutes: None,
                    wait: Vec::new(),
                };
                g.add_self_scheduled("寫手", &req).unwrap();
            }
            g.jobs[1..].iter().map(|j| j.name.clone()).collect()
        };
        let job = sched.store.lock().await.jobs[0].clone();
        let say_flight = sched.lanes.take_off(&names[2], None, "寫手", "c").unwrap();
        let one = sched.lanes.take_off(&names[0], None, "寫手", "a").unwrap();
        assert!(!sched.hold_until_ready(&job, Utc::now()).await, "一個模型回合＋一個 say= 還沒到上限 2");
        let two = sched.lanes.take_off(&names[1], None, "寫手", "b").unwrap();
        let job = sched.store.lock().await.jobs[0].clone();
        assert!(sched.hold_until_ready(&job, Utc::now()).await, "兩個模型回合在飛＝滿了");
        drop((one, two, say_flight));

        // say= 本身不受容量閘影響。
        crate::cron::ready::tests::fake_proc(&proc_root, 99.0, 99.0, 1);
        let say = sched.store.lock().await.jobs[3].clone();
        assert!(say.notify_only);
        assert!(!sched.hold_until_ready(&say, Utc::now()).await, "純文字提醒不等容量");
    }

    #[test]
    fn the_long_wait_notice_says_what_is_still_missing() {
        let mut job = CronJob {
            id: Some(12),
            ..serde_yaml::from_str::<CronJob>("name: relay\nschedule: !once_at \"2026-11-28T22:00\"\nagent: a\nprompt: 接著做第二段\n").unwrap()
        };
        let since: chrono::DateTime<Utc> = "2026-11-28T14:00:00Z".parse().unwrap();
        let text = long_wait_notice(&job, since, "#9 跑完、CPU 壓力 70.0%（上限 60%）");
        assert!(text.contains("#12") && text.contains("11/28 22:00") && text.contains("12 小時"), "{text}");
        assert!(text.contains("#9 跑完") && text.contains("CPU 壓力"), "要寫明還在等什麼：{text}");
        job.id = None;
        assert!(!long_wait_notice(&job, since, "x").contains('#'));
    }

    /// 呼叫點：等太久的通知是從 hold_until_ready 發出去的。
    #[test]
    fn hold_until_ready_posts_the_long_wait_notice_in_the_jobs_topic() {
        let src = strip_comment_lines(include_str!("scheduler.rs"));
        let body = &src[src.find("async fn hold_until_ready(").unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        for needle in [".note_waiting(&job.name", "long_wait_notice(job", "tokio::spawn(", ".try_post_notice(&agent", ".mark_noticed(&name", ".clear_waiting(&job.name", "Load::read("] {
            assert!(body.contains(needle), "hold_until_ready 少了 {needle}");
        }
    }

    /// 正式環境要開容量閘，讀真的 /proc。
    #[test]
    fn main_turns_on_the_capacity_gate_with_the_real_proc() {
        let src = main_code_only();
        assert!(src.contains(&[".with_capacity_gate(", "\"/proc\")"].concat()), "main.rs 要開容量閘");
    }

    /// main.rs 測試區以前、剝掉註解行的原始碼：註解掉的呼叫不算接線。
    fn main_code_only() -> String {
        strip_comment_lines(include_str!("../main.rs").split("#[cfg(test)]").next().unwrap())
    }

    /// Drops `//` lines and `/* … */` blocks (nested not supported).
    fn strip_comment_lines(src: &str) -> String {
        let mut out = String::new();
        let mut rest = src;
        // A block opens at `/*` that starts a token (`evals/*.yaml` in a string does not).
        let opens = |r: &str| r.match_indices("/*").map(|(i, _)| i).find(|&i| i == 0 || r[..i].ends_with(char::is_whitespace));
        while let Some(i) = opens(rest) {
            out.push_str(&rest[..i]);
            match rest[i..].find("*/") {
                Some(j) => rest = &rest[i + j + 2..],
                None => {
                    rest = "";
                    break;
                }
            }
        }
        out.push_str(rest);
        out.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn a_commented_out_call_does_not_count_as_wired() {
        let call = [".with_capacity_gate(", "\"/proc\")"].concat();
        let commented = format!("    // {call}\n    let x = 1;\n    /// {call}\n");
        assert!(!strip_comment_lines(&commented).contains(&call));
        let live = format!("        {call}\n");
        assert!(strip_comment_lines(&live).contains(&call));
        let block = format!("    /* {call}\n       .with_x() */\n    let y = 2;\n");
        assert!(!strip_comment_lines(&block).contains(&call), "區塊註解也不算");
        assert!(strip_comment_lines(&block).contains("let y = 2;"));
    }

    /// 正式環境要接上「誰正在跟哪個 agent 對話」，idle: 才看得到人的回合。
    #[test]
    fn main_wires_the_turn_registry_into_the_scheduler() {
        let src = main_code_only();
        let needle = [".with_turn_registry(", "services.in_flight.clone())"].concat();
        assert!(src.contains(&needle), "main.rs 要把 in_flight 交給排程");
    }
}
