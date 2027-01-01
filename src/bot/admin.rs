
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Mutex;
use tracing::warn;

use crate::bot::commands::CommandId;
use crate::bot::effort::EffortLevel;

/// Shared in-memory map from agent name → user-pinned default effort, plus
/// the disk path it gets persisted to so restarts don't wipe the map.
///
/// Cloning the [`EffortOverrides`] handle is cheap (refcount bump on the
/// inner `Arc`); pass by value when wiring through `BotServices`.
#[derive(Clone, Default, Debug)]
pub struct EffortOverrides {
    inner: Arc<Mutex<HashMap<String, EffortLevel>>>,
    /// If set, every successful `set()` writes the snapshot here. `None` =
    /// in-memory only (used by tests).
    path: Option<PathBuf>,
}

impl EffortOverrides {
    /// Build an empty in-memory override map (no disk persistence).
    /// Used by tests and as the default; production wires `from_file`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build an override map that persists to `path`. If the file already
    /// exists, load its contents; missing or unreadable files start empty
    /// (with a warn-log) so first boot doesn't error.
    pub fn from_file(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let inner = match std::fs::read_to_string(&path) {
            Ok(s) => match serde_json::from_str::<HashMap<String, EffortLevel>>(&s) {
                Ok(map) => map,
                Err(e) => {
                    warn!(
                        target: "kage::bot::admin",
                        path = %path.display(),
                        error = %e,
                        "effort_overrides.json parse failed — starting empty"
                    );
                    HashMap::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => {
                warn!(
                    target: "kage::bot::admin",
                    path = %path.display(),
                    error = %e,
                    "effort_overrides.json read failed — starting empty"
                );
                HashMap::new()
            }
        };
        Self {
            inner: Arc::new(Mutex::new(inner)),
            path: Some(path),
        }
    }

    /// Look up the override for `agent`. Returns `None` when nothing has
    /// been set — caller should fall back to [`EffortLevel::default()`].
    pub async fn get(&self, agent: &str) -> Option<EffortLevel> {
        self.inner.lock().await.get(agent).copied()
    }

    /// Pin `effort` as the default for `agent`. Replaces any prior value.
    /// Best-effort persists to disk if [`Self::from_file`] was used.
    pub async fn set(&self, agent: impl Into<String>, effort: EffortLevel) {
        let mut guard = self.inner.lock().await;
        guard.insert(agent.into(), effort);
        if let Some(path) = self.path.as_deref() {
            persist_snapshot(path, &guard);
        }
    }

    /// Snapshot of every override — used by the agent picker so the
    /// keyboard can hint the current level next to each name.
    pub async fn snapshot(&self) -> HashMap<String, EffortLevel> {
        self.inner.lock().await.clone()
    }
}

fn persist_snapshot(path: &Path, snapshot: &HashMap<String, EffortLevel>) {
    let Ok(json) = serde_json::to_string_pretty(snapshot) else {
        warn!(
            target: "kage::bot::admin",
            path = %path.display(),
            "effort_overrides serialize failed"
        );
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::write(path, json) {
        warn!(
            target: "kage::bot::admin",
            path = %path.display(),
            error = %e,
            "effort_overrides.json write failed"
        );
    }
}

/// Parsed `/effort` command kinds. The pipeline only needs to distinguish
/// "user typed the trigger" from anything else — actual UX rendering
/// happens in the teloxide adapter.
#[derive(Debug, PartialEq, Eq)]
pub enum EffortCommand {
    /// User typed exactly `/effort` (any case, optional trailing whitespace).
    /// Bot should render the agent picker (or skip to level picker when in
    /// a thread bound to a specific agent — that decision lives in the
    /// teloxide layer because it needs `BotServices` to resolve the
    /// thread_id → agent mapping).
    AgentPicker,
}

/// Audit follow-up #58 (A-6): shared bare-slash-command match used by
/// `/effort`, `/restart`, `/model` etc. — strip optional `@botname`
/// suffix and compare case-insensitively. Caller passes the command
/// from the registry in `commands.rs`.
fn matches_bare_command(text: &str, command: CommandId) -> bool {
    let trimmed = text.trim();
    let head = trimmed.split('@').next().unwrap_or(trimmed);
    head.eq_ignore_ascii_case(command.keyword())
}

/// Audit follow-up #58 (A-6): shared with-body slash-command match
/// used by `/dev`, `/broadcast` etc. Returns `Some(body)` (possibly
/// empty) when `text` starts with `keyword`; caller decides how to
/// react to an empty body.
fn parse_command_with_body(text: &str, command: CommandId) -> Option<String> {
    let trimmed = text.trim_start();
    let (head, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((h, r)) => (h, r.trim()),
        None => (trimmed.trim_end(), ""),
    };
    let head_no_bot = head.split('@').next().unwrap_or(head);
    if head_no_bot.eq_ignore_ascii_case(command.keyword()) {
        Some(rest.to_string())
    } else {
        None
    }
}

/// Detect whether `text` is the `/effort` slash command (no arguments —
/// arguments are intentionally rejected per the button-UX directive).
/// Case-insensitive on the keyword. Accepts both `/effort` and the
/// `/effort@<botname>` form that TG group clients sometimes append when
/// multiple bots are present in the chat.
pub fn parse_effort_command(text: &str) -> Option<EffortCommand> {
    if matches_bare_command(text, CommandId::Effort) {
        Some(EffortCommand::AgentPicker)
    } else {
        None
    }
}

/// Detect `/restart` — owner-only command that asks the daemon to
/// exit cleanly. The PowerShell watchdog (`scripts/kage-watchdog.ps1`)
/// is expected to respawn it. Accepts `/restart` and `/restart@bot`.
pub fn parse_restart_command(text: &str) -> bool {
    matches_bare_command(text, CommandId::Restart)
}

pub fn parse_deploy_command(text: &str) -> bool {
    matches_bare_command(text, CommandId::Deploy)
}

pub fn parse_trace_command(text: &str) -> bool {
    matches_bare_command(text, CommandId::Trace)
}

/// Decide whether `/restart` should spawn its own replacement before
/// exiting, or just exit and let an external supervisor bring it back.
///
/// The watchdog (`scripts/kage-watchdog.ps1`) exports `KAGE_WATCHDOG=1`
/// before launching kage. When that flag is present we must **not**
/// self-spawn: the watchdog already respawns on exit, so a self-spawned
/// replacement plus the watchdog's respawn means two daemons long-poll
/// the same bot token and Telegram answers 409 Conflict — the "flaky
/// restart". When the flag is absent we're standalone, and self-spawn is
/// the only way `/restart` brings the daemon back.
///
/// `watchdog_flag` is the value of `KAGE_WATCHDOG` (`None` if unset).
pub fn should_self_respawn(watchdog_flag: Option<&str>) -> bool {
    !matches!(watchdog_flag, Some(v) if !v.is_empty() && v != "0")
}

pub fn looks_like_command(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with('/')
        && t.chars()
            .nth(1)
            .map(|c| c.is_ascii_alphanumeric())
            .unwrap_or(false)
}

pub fn parse_dev_command(text: &str) -> Option<String> {
    parse_command_with_body(text, CommandId::Dev)
}

pub fn parse_newagent_command(text: &str) -> Option<String> {
    parse_command_with_body(text, CommandId::Newagent)
}

/// Detect `/joblist` — owner command to view and manage scheduled jobs.
pub fn parse_joblist_command(text: &str) -> bool {
    matches_bare_command(text, CommandId::Joblist)
}

/// Inline-button callbacks for the `/joblist` job management menu.
///
/// Wire format (kept under TG's 64-byte callback_data limit):
/// - `jc:<name>`  → user clicked "取消" for a job — write the change
#[derive(Debug, PartialEq, Eq)]
pub enum JobCancelCallback {
    /// User confirmed cancellation of `name`. Remove from schedule.yaml.
    Cancel { name: String },
}

impl JobCancelCallback {
    const PREFIX: &'static str = "jc:";
    const MAX_NAME_BYTES: usize = 60; // 64 − len("jc:") − 1 byte safety

    pub fn to_data(name: &str) -> String {
        let truncated = truncate_to_bytes(name, Self::MAX_NAME_BYTES);
        format!("{}{}", Self::PREFIX, truncated)
    }

    pub fn from_data(data: &str) -> Option<Self> {
        let name = data.strip_prefix(Self::PREFIX)?;
        if name.is_empty() {
            return None;
        }
        Some(JobCancelCallback::Cancel {
            name: name.to_string(),
        })
    }
}

/// Inline-button callback for `/joblist` "⏭ 跳過下次" — skip a job's next
/// firing once via the one-time pause list.
///
/// Wire format: `js:<id>` where `<id>` is [`crate::cron::CronJob::id`]. Keying
/// on the numeric id (not the name) keeps the payload tiny and rename-safe.
#[derive(Debug, PartialEq, Eq)]
pub enum JobSkipCallback {
    /// User clicked "跳過下次" for the job with this id.
    SkipNext {
        /// Target [`crate::cron::CronJob::id`].
        id: u32,
    },
}

impl JobSkipCallback {
    const PREFIX: &'static str = "js:";

    pub fn to_data(id: u32) -> String {
        format!("{}{}", Self::PREFIX, id)
    }

    pub fn from_data(data: &str) -> Option<Self> {
        let id: u32 = data.strip_prefix(Self::PREFIX)?.parse().ok()?;
        Some(JobSkipCallback::SkipNext { id })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct JobRunNowCallback {
    /// Stable id of the recurring job.
    pub id: u32,
}

impl JobRunNowCallback {
    const PREFIX: &'static str = "jr:";

    /// Encode the job id as Telegram callback data.
    pub fn to_data(id: u32) -> String {
        format!("{}{}", Self::PREFIX, id)
    }

    /// Read a job id from matching callback data.
    pub fn from_data(data: &str) -> Option<Self> {
        let id = data.strip_prefix(Self::PREFIX)?.parse().ok()?;
        Some(Self { id })
    }
}

/// Inline-button callback for `/joblist` "🔄 重新載入" — hot-reload
/// schedule.yaml without restarting kage. Zero-arg wire format `jrl`.
#[derive(Debug, PartialEq, Eq)]
pub enum JobReloadCallback {
    /// User clicked "重新載入".
    Reload,
}

impl JobReloadCallback {
    const DATA: &'static str = "jrl";

    pub fn to_data() -> String {
        Self::DATA.to_string()
    }

    pub fn from_data(data: &str) -> Option<Self> {
        (data == Self::DATA).then_some(JobReloadCallback::Reload)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum JobCategoryCallback {
    /// Show this category's list.
    Show(crate::bot::joblist_view::JobCategory),
}

impl JobCategoryCallback {
    const PREFIX: &'static str = "jlc:";

    /// Button data for `cat`.
    pub fn to_data(cat: crate::bot::joblist_view::JobCategory) -> String {
        format!("{}{}", Self::PREFIX, cat.code())
    }

    /// Parse a button's data; anything else is `None`.
    pub fn from_data(data: &str) -> Option<Self> {
        data.strip_prefix(Self::PREFIX)
            .and_then(crate::bot::joblist_view::JobCategory::from_code)
            .map(JobCategoryCallback::Show)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum JobDoneListCallback {
    /// User clicked "已完成".
    Show,
}

impl JobDoneListCallback {
    const DATA: &'static str = "jdl";

    pub fn to_data() -> String {
        Self::DATA.to_string()
    }

    pub fn from_data(data: &str) -> Option<Self> {
        (data == Self::DATA).then_some(JobDoneListCallback::Show)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum JobPausedListCallback {
    /// User clicked "已停用".
    Show,
}

impl JobPausedListCallback {
    const DATA: &'static str = "jpl";

    pub fn to_data() -> String {
        Self::DATA.to_string()
    }

    pub fn from_data(data: &str) -> Option<Self> {
        (data == Self::DATA).then_some(JobPausedListCallback::Show)
    }
}

/// Inline-button callback for `/joblist` "✖ 關閉" — remove the list message
/// the button sits under. Nothing else changes: no job, pause or state is
/// touched, and running `/joblist` again shows the same list. Wire format `jcl`.
#[derive(Debug, PartialEq, Eq)]
pub enum JobCloseCallback {
    /// User clicked "關閉".
    Close,
}

impl JobCloseCallback {
    const DATA: &'static str = "jcl";

    pub fn to_data() -> String {
        Self::DATA.to_string()
    }

    pub fn from_data(data: &str) -> Option<Self> {
        (data == Self::DATA).then_some(JobCloseCallback::Close)
    }
}

/// "▶ 啟用" on the ⏸ list: re-enable the job with this id. Wire format
/// `je:<id>` — keyed on the id like skip, so a rename cannot misfire it.
#[derive(Debug, PartialEq, Eq)]
pub enum JobEnableCallback {
    /// User clicked "啟用" for the job with this id.
    Enable {
        /// Target [`crate::cron::CronJob::id`].
        id: u32,
    },
}

impl JobEnableCallback {
    const PREFIX: &'static str = "je:";

    pub fn to_data(id: u32) -> String {
        format!("{}{}", Self::PREFIX, id)
    }

    pub fn from_data(data: &str) -> Option<Self> {
        let id: u32 = data.strip_prefix(Self::PREFIX)?.parse().ok()?;
        Some(JobEnableCallback::Enable { id })
    }
}

/// Truncate `s` to at most `max_bytes` UTF-8 bytes, keeping whole chars.
fn truncate_to_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn parse_job_command(text: &str) -> Option<String> {
    parse_command_with_body(text, CommandId::Job)
}

pub fn parse_broadcast_command(text: &str) -> Option<String> {
    parse_command_with_body(text, CommandId::Broadcast)
}

/// Parsed callback data sent back when the owner clicks an inline button.
///
/// Wire format (kept under TG's 64-byte callback_data limit):
/// - `eff_a:<agent>`         → owner picked an agent, show level picker
/// - `eff_s:<agent>:<n>`     → owner picked level n for agent
/// - `eff_c`                 → owner clicked ✗ 取消 (cancel any menu)
#[derive(Debug, PartialEq, Eq)]
pub enum EffortCallback {
    /// Agent picked — render the L1..L5 picker for this agent next.
    PickedAgent { agent: String },
    /// Level picked — commit to the overrides map.
    PickedLevel { agent: String, level: EffortLevel },
    /// User pressed ✗ 取消 — caller should dismiss the menu (edit the
    /// message to "已取消" and drop the keyboard).
    Cancel,
}

impl EffortCallback {
    /// Serialize for the `callback_data` field on `InlineKeyboardButton`.
    pub fn to_data(&self) -> String {
        match self {
            EffortCallback::PickedAgent { agent } => format!("eff_a:{agent}"),
            EffortCallback::PickedLevel { agent, level } => {
                format!("eff_s:{agent}:{}", level.as_u8())
            }
            EffortCallback::Cancel => "eff_c".to_string(),
        }
    }

    /// Parse an inbound `callback_data` string. Returns `None` for anything
    /// that doesn't look like an effort callback — caller should treat as
    /// "not for us" and let the dispatcher fall through.
    pub fn from_data(data: &str) -> Option<Self> {
        if data == "eff_c" {
            return Some(EffortCallback::Cancel);
        }
        if let Some(rest) = data.strip_prefix("eff_a:") {
            if rest.is_empty() {
                return None;
            }
            return Some(EffortCallback::PickedAgent {
                agent: rest.to_string(),
            });
        }
        if let Some(rest) = data.strip_prefix("eff_s:") {
            // Split from the right so an agent name containing `:` (rare but
            // legal in TG, unlikely in practice) doesn't fool us.
            let (agent, level_str) = rest.rsplit_once(':')?;
            if agent.is_empty() {
                return None;
            }
            let level_num: u8 = level_str.parse().ok()?;
            let level = EffortLevel::from_u8(level_num)?;
            return Some(EffortCallback::PickedLevel {
                agent: agent.to_string(),
                level,
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_command_basic() {
        assert_eq!(parse_effort_command("/effort"), Some(EffortCommand::AgentPicker));
        assert_eq!(parse_effort_command("/EFFORT"), Some(EffortCommand::AgentPicker));
        assert_eq!(parse_effort_command("  /Effort  "), Some(EffortCommand::AgentPicker));
    }

    #[test]
    fn parse_command_with_bot_suffix() {
        // TG group/supergroup clients sometimes append `@<botname>` when
        // routing a command among multiple bots in the chat.
        assert_eq!(
            parse_effort_command("/effort@kagebot"),
            Some(EffortCommand::AgentPicker)
        );
        assert_eq!(
            parse_effort_command("/Effort@some_bot"),
            Some(EffortCommand::AgentPicker)
        );
    }

    #[test]
    fn parse_command_rejects_args() {
        // Per button-UX directive — args explicitly rejected. User must
        // click buttons; no CLI variants like `/effort travel 4`.
        assert_eq!(parse_effort_command("/effort travel 4"), None);
        assert_eq!(parse_effort_command("/effort_x"), None);
    }

    #[test]
    fn parse_command_non_effort() {
        assert_eq!(parse_effort_command("/help"), None);
        assert_eq!(parse_effort_command("hello"), None);
        assert_eq!(parse_effort_command(""), None);
    }

    #[test]
    fn parse_restart_command_basic() {
        assert!(parse_restart_command("/restart"));
        assert!(parse_restart_command("/RESTART"));
        assert!(parse_restart_command("  /Restart  "));
    }

    #[test]
    fn parse_deploy_command_basic() {
        assert!(parse_deploy_command("/deploy"));
        assert!(parse_deploy_command("/Deploy"));
        assert!(parse_deploy_command("/deploy@kagebot"));
        assert!(!parse_deploy_command("/deployment"));
        assert!(!parse_deploy_command("deploy"));
    }

    #[test]
    fn parse_trace_command_basic() {
        assert!(parse_trace_command("/trace"));
        assert!(parse_trace_command("/Trace@kagebot"));
        assert!(!parse_trace_command("/tracer"));
        assert!(!parse_trace_command("trace"));
    }

    #[test]
    fn parse_restart_command_with_bot_suffix() {
        assert!(parse_restart_command("/restart@kagebot"));
    }

    #[test]
    fn parse_restart_command_rejects_others() {
        assert!(!parse_restart_command("/restart_now"));
        assert!(!parse_restart_command("restart"));
        assert!(!parse_restart_command("/effort"));
    }

    #[test]
    fn self_respawn_when_standalone() {
        // No watchdog managing us → self-spawn is the only way back.
        assert!(should_self_respawn(None));
        assert!(should_self_respawn(Some("")));
        assert!(should_self_respawn(Some("0")));
    }

    #[test]
    fn no_self_respawn_under_watchdog() {
        // Watchdog respawns on exit → self-spawn would mean two daemons
        // (Telegram 409). Just exit and let the watchdog bring it back.
        assert!(!should_self_respawn(Some("1")));
        assert!(!should_self_respawn(Some("true")));
    }

    #[test]
    fn parse_dev_command_picks_text() {
        assert_eq!(parse_dev_command("/dev fix the rename bug"), Some("fix the rename bug".into()));
        assert_eq!(parse_dev_command("/DEV check kage.log"), Some("check kage.log".into()));
        assert_eq!(parse_dev_command("/dev@kagebot search src"), Some("search src".into()));
    }

    #[test]
    fn parse_dev_command_empty_text() {
        // `/dev` alone returns Some("") — caller decides what to do.
        assert_eq!(parse_dev_command("/dev"), Some("".into()));
        assert_eq!(parse_dev_command("/dev   "), Some("".into()));
    }

    #[test]
    fn parse_dev_command_rejects_others() {
        assert_eq!(parse_dev_command("/develop something"), None);
        assert_eq!(parse_dev_command("dev fix"), None);
        assert_eq!(parse_dev_command(""), None);
    }

    #[test]
    fn parse_joblist_command_basic() {
        assert!(parse_joblist_command("/joblist"));
        assert!(parse_joblist_command("/JOBLIST"));
        assert!(parse_joblist_command("/joblist@kagebot"));
    }

    #[test]
    fn parse_joblist_command_rejects_args() {
        assert!(!parse_joblist_command("/joblist something"));
        assert!(!parse_joblist_command("/joblists"));
    }

    #[test]
    fn job_cancel_callback_round_trip() {
        let data = JobCancelCallback::to_data("備餐提醒-0800");
        assert_eq!(JobCancelCallback::from_data(&data), Some(JobCancelCallback::Cancel { name: "備餐提醒-0800".into() }));
    }

    #[test]
    fn job_cancel_callback_rejects_empty() {
        assert_eq!(JobCancelCallback::from_data("jc:"), None);
        assert_eq!(JobCancelCallback::from_data("other"), None);
    }

    #[test]
    fn job_skip_callback_round_trip() {
        let data = JobSkipCallback::to_data(7);
        assert_eq!(data, "js:7");
        assert_eq!(
            JobSkipCallback::from_data(&data),
            Some(JobSkipCallback::SkipNext { id: 7 })
        );
    }

    #[test]
    fn job_skip_callback_rejects_bad_input() {
        assert_eq!(JobSkipCallback::from_data("js:"), None);
        assert_eq!(JobSkipCallback::from_data("js:abc"), None);
        assert_eq!(JobSkipCallback::from_data("jc:2"), None);
        assert_eq!(JobSkipCallback::from_data("other"), None);
    }

    #[test]
    fn job_paused_list_and_enable_callbacks_round_trip() {
        assert_eq!(JobPausedListCallback::to_data(), "jpl");
        assert_eq!(
            JobPausedListCallback::from_data("jpl"),
            Some(JobPausedListCallback::Show)
        );
        assert_eq!(JobPausedListCallback::from_data("jdl"), None);
        assert_eq!(JobEnableCallback::to_data(42), "je:42");
        assert_eq!(
            JobEnableCallback::from_data("je:42"),
            Some(JobEnableCallback::Enable { id: 42 })
        );
        assert_eq!(JobEnableCallback::from_data("je:"), None);
        assert_eq!(JobEnableCallback::from_data("js:42"), None);
    }

    #[test]
    fn job_category_callback_round_trips_every_category() {
        use crate::bot::joblist_view::JobCategory;
        for cat in JobCategory::ALL {
            let data = JobCategoryCallback::to_data(cat);
            assert!(data.len() < 64, "{data}");
            assert_eq!(JobCategoryCallback::from_data(&data), Some(JobCategoryCallback::Show(cat)));
        }
        assert_eq!(JobCategoryCallback::from_data("jlc:"), None);
        assert_eq!(JobCategoryCallback::from_data("jlc:xyz"), None);
        assert_eq!(JobCategoryCallback::from_data("jdl"), None);
    }

    #[test]
    fn job_done_list_callback_round_trip() {
        assert_eq!(JobDoneListCallback::to_data(), "jdl");
        assert_eq!(
            JobDoneListCallback::from_data("jdl"),
            Some(JobDoneListCallback::Show)
        );
        assert_eq!(JobDoneListCallback::from_data("jrl"), None);
        assert_eq!(JobDoneListCallback::from_data("jdl:1"), None);
        assert_eq!(JobDoneListCallback::from_data(""), None);
    }

    #[test]
    fn job_reload_callback_round_trip() {
        assert_eq!(JobReloadCallback::to_data(), "jrl");
        assert_eq!(
            JobReloadCallback::from_data("jrl"),
            Some(JobReloadCallback::Reload)
        );
        assert_eq!(JobReloadCallback::from_data("js:1"), None);
        assert_eq!(JobReloadCallback::from_data(""), None);
    }

    #[test]
    fn job_close_callback_round_trip_and_no_other_job_button_takes_it() {
        assert_eq!(JobCloseCallback::to_data(), "jcl");
        assert_eq!(JobCloseCallback::from_data("jcl"), Some(JobCloseCallback::Close));
        for other in ["jc:x", "jrl", "jdl", "jpl", "jlc:r", "js:1", "je:1", "jr:1", "jcl:1", ""] {
            assert_eq!(JobCloseCallback::from_data(other), None, "{other}");
        }
        // The close press must not be read as any other /joblist button
        // (cancel especially — that one deletes a job).
        let data = JobCloseCallback::to_data();
        assert_eq!(JobCancelCallback::from_data(&data), None);
        assert_eq!(JobSkipCallback::from_data(&data), None);
        assert_eq!(JobRunNowCallback::from_data(&data), None);
        assert_eq!(JobReloadCallback::from_data(&data), None);
        assert_eq!(JobCategoryCallback::from_data(&data), None);
        assert_eq!(JobDoneListCallback::from_data(&data), None);
        assert_eq!(JobPausedListCallback::from_data(&data), None);
        assert_eq!(JobEnableCallback::from_data(&data), None);
        assert!(crate::calendar::CalendarCallback::from_data(&data).is_none());
    }

    #[test]
    fn job_cancel_callback_long_name_truncated_round_trips() {
        let long = "a".repeat(100);
        let data = JobCancelCallback::to_data(&long);
        assert!(data.len() <= 64);
        // from_data returns a truncated name but still parses
        assert!(JobCancelCallback::from_data(&data).is_some());
    }

    #[test]
    fn parse_job_command_picks_text() {
        assert_eq!(parse_job_command("/job 每天早上 8 點提醒備餐"), Some("每天早上 8 點提醒備餐".into()));
        assert_eq!(parse_job_command("/JOB 市場開盤提醒"), Some("市場開盤提醒".into()));
        assert_eq!(parse_job_command("/job@kagebot 檢查庫存"), Some("檢查庫存".into()));
    }

    #[test]
    fn parse_job_command_empty_body() {
        assert_eq!(parse_job_command("/job"), Some("".into()));
        assert_eq!(parse_job_command("/job   "), Some("".into()));
    }

    #[test]
    fn parse_job_command_rejects_others() {
        assert_eq!(parse_job_command("/jobs something"), None);
        assert_eq!(parse_job_command("job setup"), None);
        assert_eq!(parse_job_command(""), None);
    }

    #[test]
    fn parse_broadcast_command_picks_text() {
        assert_eq!(
            parse_broadcast_command("/broadcast 請整理你的記憶架構"),
            Some("請整理你的記憶架構".into())
        );
        assert_eq!(
            parse_broadcast_command("/BROADCAST hello all"),
            Some("hello all".into())
        );
        assert_eq!(
            parse_broadcast_command("/broadcast@kagebot ping"),
            Some("ping".into())
        );
    }

    #[test]
    fn parse_broadcast_command_empty_text() {
        assert_eq!(parse_broadcast_command("/broadcast"), Some("".into()));
        assert_eq!(parse_broadcast_command("/broadcast   "), Some("".into()));
    }

    #[test]
    fn parse_broadcast_command_rejects_others() {
        assert_eq!(parse_broadcast_command("/broadcasts something"), None);
        assert_eq!(parse_broadcast_command("broadcast hello"), None);
        assert_eq!(parse_broadcast_command(""), None);
        assert_eq!(parse_broadcast_command("/broadcast_x"), None);
    }

    #[test]
    fn callback_round_trip_picked_agent() {
        let cb = EffortCallback::PickedAgent {
            agent: "travel".to_string(),
        };
        let s = cb.to_data();
        assert_eq!(s, "eff_a:travel");
        assert_eq!(EffortCallback::from_data(&s), Some(cb));
    }

    #[test]
    fn callback_round_trip_picked_level() {
        for n in 1..=5u8 {
            let level = EffortLevel::from_u8(n).unwrap();
            let cb = EffortCallback::PickedLevel {
                agent: "總管".to_string(),
                level,
            };
            let s = cb.to_data();
            assert_eq!(s, format!("eff_s:總管:{}", n));
            assert_eq!(EffortCallback::from_data(&s), Some(cb));
        }
    }

    #[test]
    fn callback_round_trip_cancel() {
        let cb = EffortCallback::Cancel;
        assert_eq!(cb.to_data(), "eff_c");
        assert_eq!(EffortCallback::from_data("eff_c"), Some(EffortCallback::Cancel));
    }

    #[test]
    fn callback_rejects_garbage() {
        assert_eq!(EffortCallback::from_data("nonsense"), None);
        assert_eq!(EffortCallback::from_data(""), None);
        assert_eq!(EffortCallback::from_data("eff_a:"), None);
        assert_eq!(EffortCallback::from_data("eff_s::3"), None);
        assert_eq!(EffortCallback::from_data("eff_s:x:9"), None); // level out of range
        assert_eq!(EffortCallback::from_data("eff_s:x:abc"), None);
    }

    #[tokio::test]
    async fn overrides_set_and_get() {
        let map = EffortOverrides::new();
        assert_eq!(map.get("travel").await, None);
        map.set("travel", EffortLevel::L4).await;
        assert_eq!(map.get("travel").await, Some(EffortLevel::L4));
        // Overwrite.
        map.set("travel", EffortLevel::L2).await;
        assert_eq!(map.get("travel").await, Some(EffortLevel::L2));
    }

    #[tokio::test]
    async fn overrides_snapshot() {
        let map = EffortOverrides::new();
        map.set("總管", EffortLevel::L3).await;
        map.set("財務", EffortLevel::L5).await;
        let snap = map.snapshot().await;
        assert_eq!(snap.get("總管"), Some(&EffortLevel::L3));
        assert_eq!(snap.get("財務"), Some(&EffortLevel::L5));
    }

    #[tokio::test]
    async fn overrides_clone_share_state() {
        // EffortOverrides is Arc-wrapped — cloning a handle shares state.
        let a = EffortOverrides::new();
        let b = a.clone();
        a.set("travel", EffortLevel::L1).await;
        assert_eq!(b.get("travel").await, Some(EffortLevel::L1));
    }

    #[tokio::test]
    async fn overrides_persist_round_trip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("effort_overrides.json");

        let a = EffortOverrides::from_file(&path);
        a.set("travel", EffortLevel::L4).await;
        a.set("財務", EffortLevel::L5).await;

        // Re-load from the same path — set values must survive.
        let b = EffortOverrides::from_file(&path);
        assert_eq!(b.get("travel").await, Some(EffortLevel::L4));
        assert_eq!(b.get("財務").await, Some(EffortLevel::L5));
    }

    #[tokio::test]
    async fn overrides_missing_file_starts_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("nonexistent.json");
        let map = EffortOverrides::from_file(&path);
        assert_eq!(map.get("travel").await, None);
        // First set should create the file.
        map.set("travel", EffortLevel::L2).await;
        assert!(path.exists());
    }

    #[tokio::test]
    async fn overrides_corrupt_file_starts_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("corrupt.json");
        std::fs::write(&path, "not valid json {").unwrap();
        let map = EffortOverrides::from_file(&path);
        assert_eq!(map.get("travel").await, None);
    }

    #[test]
    fn parse_newagent_takes_the_name_as_body() {
        assert_eq!(parse_newagent_command("/newagent 故事編輯室").as_deref(), Some("故事編輯室"));
        assert_eq!(parse_newagent_command("/newagent@kagebot 小說").as_deref(), Some("小說"));
        assert_eq!(parse_newagent_command("  /newagent  讀書會  ").as_deref(), Some("讀書會"));
    }

    #[test]
    fn parse_newagent_empty_body_still_matches_so_caller_can_hint() {
        // Bare /newagent must be recognised (not fall through to dispatch)
        // so the handler can reply with usage instead of staying silent.
        assert_eq!(parse_newagent_command("/newagent").as_deref(), Some(""));
    }

    #[test]
    fn parse_newagent_ignores_unrelated_text() {
        assert!(parse_newagent_command("newagent 故事編輯室").is_none());
        assert!(parse_newagent_command("/newagents 天地").is_none());
        assert!(parse_newagent_command("幫我 /newagent 天地").is_none());
    }
}

#[cfg(test)]
mod command_shape_tests {
    use super::looks_like_command;

    #[test]
    fn command_shaped_text_is_recognized() {
        assert!(looks_like_command("/deploy"));
        assert!(looks_like_command("/deploy@kage_bot"));
        assert!(looks_like_command(" /restart"));
        assert!(looks_like_command("/job 每天 08:30 提醒"));
    }

    #[test]
    fn prose_and_degenerate_slashes_are_not_commands() {
        assert!(!looks_like_command("hello /deploy"));
        assert!(!looks_like_command("/"));
        assert!(!looks_like_command("//"));
        assert!(!looks_like_command("/ 哈"));
        assert!(!looks_like_command(""));
    }
}
