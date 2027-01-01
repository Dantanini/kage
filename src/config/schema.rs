//! Typed config schema. See examples/config.yaml.
//!
//! Design notes:
//! - **Roles** is the only place chat_ids are referenced; agents use role names.
//! - **Cron** strings are kept as opaque `String` here; scheduler parses later.
//! - **Defaults** are minimal — explicit > implicit, so missing required fields fail loudly.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Top-level config (root of `config.yaml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Schema version — bump on breaking changes.
    pub version: u32,

    /// Map of role name → role spec. The only place chat_ids appear.
    pub roles: HashMap<String, RoleSpec>,

    /// Defaults for agents registered in `agents`.
    #[serde(default)]
    pub agent_defaults: AgentDefaults,

    /// List of registered agents.
    pub agents: Vec<AgentSpec>,

    /// Kokoro (memory layer) settings.
    pub kokoro: KokoroConfig,

    /// Routing settings (LLM models, confidence thresholds, fallback agent).
    pub routing: RoutingConfig,

    /// Reviewer settings.
    pub reviewer: ReviewerConfig,

    /// Audit log settings.
    pub audit: AuditConfig,

    /// Admin command settings (`/admin`, `/status` etc.).
    pub admin: AdminConfig,

    #[serde(default)]
    pub dev_agent: Option<DevAgentSpec>,

    #[serde(default)]
    pub calendars: Vec<CalendarSpec>,

    #[serde(default)]
    pub calendar_check: Option<CalendarCheckSpec>,

    #[serde(default)]
    pub calendar_reminders: Option<CalendarRemindersSpec>,

    #[serde(default)]
    pub voice: VoiceSpec,

    /// Videos sent to kage. Absent = defaults: frames and sound are taken
    /// when ffmpeg is installed. See [`crate::bot::video_digest`].
    #[serde(default)]
    pub video: VideoSpec,

    /// Evidence-driven follow-ups for open conversations.
    #[serde(default)]
    pub proactive: crate::proactive::Settings,

    /// The language scheduled replies are read in: `zh-Hant` (also when
    /// absent), `en`, or `off`. A scheduled reply written in another language
    /// is rewritten once before it is posted. See
    /// [`crate::cron::reply_language`].
    #[serde(default)]
    pub reply_language: crate::cron::reply_language::ReplyLanguage,

    /// Phone calls through a live speech model ([`crate::voice_call`]).
    /// Absent = off.
    #[serde(default)]
    pub voice_call: crate::voice_call::Settings,

    /// Pages that open inside Telegram and report back
    /// ([`crate::miniapp`]). Absent = off.
    #[serde(default)]
    pub miniapp: crate::miniapp::Settings,

    /// Which model and effort 輕／中／重 mean for scheduled turns, per vendor
    /// ([`crate::bot::job_tier`]). Absent = the built-in table.
    #[serde(default)]
    pub schedule_tiers: crate::bot::job_tier::TierSettings,

    /// Repositories whose pull requests the owner may merge from a card an
    /// agent asked for ([`crate::bot::merge_request`]). Absent = none: off.
    #[serde(default)]
    pub merge_requests: crate::bot::merge_request::Settings,

    /// A notice the moment free space on the data disk is low. Absent = on,
    /// with the default threshold. See [`crate::cron::disk_watch`].
    #[serde(default)]
    pub disk_watch: DiskWatchSpec,
}

/// Free-space watch. Free space on the filesystem holding the data directory
/// is measured every few minutes; the first reading below the threshold
/// posts one notice into the main agent's topic, and the next notice waits
/// until space has recovered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskWatchSpec {
    /// Free space, in GiB, below which the notice is sent. Absent = the
    /// smaller of 40 GiB and 15% of the disk; `0` = no notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_free_gib: Option<u64>,
}

/// Defaults shared by registered agents.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentDefaults {
    /// Shared skills offered to agents that omit `boundary.allowed_skills`.
    #[serde(default)]
    pub allowed_skills: Vec<String>,
}

/// Voice in / out. Transcription runs on this machine (faster-whisper in
/// kage's own venv); the spoken reply text is sent to Microsoft's edge-tts
/// service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceSpec {
    /// `local` = transcribe Telegram voice/audio on this machine; `off` =
    /// tell the sender voice input is off.
    #[serde(default = "default_stt")]
    pub stt: SttMode,
    /// `edge` = a turn that came in as voice also gets its reply spoken;
    /// `off` = text only.
    #[serde(default = "default_tts")]
    pub tts: TtsMode,
    /// edge-tts voice name.
    #[serde(default = "default_tts_voice")]
    pub tts_voice: String,
    /// Longest stretch of the reply read aloud, in characters; the rest is
    /// left to the text (「完整內容請看文字」).
    #[serde(default = "default_tts_max_chars")]
    pub tts_max_chars: usize,
    /// faster-whisper model name.
    #[serde(default = "default_stt_model")]
    pub stt_model: String,
    /// Whisper language code; empty = auto-detect.
    #[serde(default = "default_stt_language")]
    pub stt_language: String,
    /// The venv holding faster-whisper + edge-tts. Absent =
    /// `<data_dir>/voice/venv` (scripts/voice_setup.sh builds it).
    #[serde(default)]
    pub venv: Option<PathBuf>,
}

/// Videos sent to kage. Frames and the soundtrack are taken on this machine
/// with ffmpeg when it is installed; without it, or when taking them fails,
/// the agent gets the original file and a line saying so.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoSpec {
    /// `true` = sample frames into contact sheets and transcribe the
    /// soundtrack; `false` = hand the agent the file only.
    #[serde(default = "default_video_digest")]
    pub digest: bool,
    /// Most frames sampled from one video (1 to 64), spread evenly.
    #[serde(default = "default_video_frames")]
    pub frames: u32,
    /// Longest stretch of the soundtrack that is transcribed, in minutes;
    /// `0` = none. Transcription also needs `voice.stt: local`.
    #[serde(default = "default_video_transcript_minutes")]
    pub transcript_minutes: u32,
}

fn default_video_digest() -> bool {
    true
}
fn default_video_frames() -> u32 {
    16
}
fn default_video_transcript_minutes() -> u32 {
    // Local transcription has three minutes in all. On a small machine it
    // runs at roughly a third of real time when idle: five minutes of sound
    // fits with room to spare, ten does not.
    5
}

impl Default for VideoSpec {
    fn default() -> Self {
        Self {
            digest: default_video_digest(),
            frames: default_video_frames(),
            transcript_minutes: default_video_transcript_minutes(),
        }
    }
}

#[cfg(test)]
mod video_spec_tests {
    use super::*;

    #[test]
    fn an_absent_or_partial_video_section_takes_the_defaults() {
        let absent = VideoSpec::default();
        assert_eq!((absent.digest, absent.frames, absent.transcript_minutes), (true, 16, 5));
        let partial: VideoSpec = serde_yaml::from_str("frames: 8\n").unwrap();
        assert_eq!((partial.digest, partial.frames, partial.transcript_minutes), (true, 8, 5));
        let off: VideoSpec = serde_yaml::from_str("digest: false\ntranscript_minutes: 0\n").unwrap();
        assert_eq!((off.digest, off.frames, off.transcript_minutes), (false, 16, 0));
    }

    /// The service is started with the `video:` section of its configuration.
    #[test]
    fn the_service_is_given_the_video_section() {
        let config = include_str!("schema.rs").split("#[cfg(test)]").next().unwrap();
        assert!(config.contains("    #[serde(default)]\n    pub video: VideoSpec,"));
        let main = include_str!("../main.rs");
        assert!(main.contains(&format!("video: cfg.{}.clone(),", "video")));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SttMode {
    Local,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TtsMode {
    Edge,
    Off,
}

fn default_stt() -> SttMode {
    SttMode::Local
}
fn default_tts() -> TtsMode {
    TtsMode::Edge
}
fn default_tts_voice() -> String {
    "zh-TW-HsiaoChenNeural".to_string()
}
fn default_tts_max_chars() -> usize {
    300
}
fn default_stt_model() -> String {
    "small".to_string()
}
fn default_stt_language() -> String {
    "zh".to_string()
}

impl Default for VoiceSpec {
    fn default() -> Self {
        Self {
            stt: default_stt(),
            tts: default_tts(),
            tts_voice: default_tts_voice(),
            tts_max_chars: default_tts_max_chars(),
            stt_model: default_stt_model(),
            stt_language: default_stt_language(),
            venv: None,
        }
    }
}

/// Evening "tomorrow" digest + a reminder before each timed event, derived
/// from kage's calendar copies (so a move or delete on a phone moves or
/// drops the reminder by itself).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CalendarRemindersSpec {
    /// Whose topic receives them (e.g. Jobs).
    pub post_to: String,
    /// Taipei `HH:MM` for the "明天行程" digest; posted only when tomorrow has
    /// events.
    #[serde(default = "default_digest_at")]
    pub digest_at: String,
    /// Minutes before a timed event's start to remind (1..=1440).
    #[serde(default = "default_before_minutes")]
    pub before_minutes: i64,
}

fn default_digest_at() -> String {
    "21:00".to_string()
}

fn default_before_minutes() -> i64 {
    60
}

/// Who checks a calendar change, with which model, and where a problem is
/// posted. kage's own rule checks run first and are handed to this agent,
/// which says 「無異常」 (nothing is posted) or names the problem.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CalendarCheckSpec {
    /// Whose identity and memory run the check — the agent that knows the
    /// family's arrangements beyond the calendar (e.g. 總管).
    pub agent: String,
    /// Whose topic receives a notice (e.g. Jobs).
    pub post_to: String,
    /// Model override for the check, set together with `model` (e.g.
    /// `claude` + `sonnet`); both absent = the agent's own model.
    #[serde(default)]
    pub dispatcher: Option<DispatcherKind>,
    /// See `dispatcher`.
    #[serde(default)]
    pub model: Option<String>,
    /// Effort tier 1..=5 for the check turn.
    #[serde(default = "default_check_effort")]
    pub effort: u8,
}

fn default_check_effort() -> u8 {
    2
}

/// One shared Google calendar and the agents whose turns carry it.
///
/// The owner shares the calendar with the service account's e-mail; that
/// share is the authorisation. This entry only says who inside kage sees it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CalendarSpec {
    /// Display name used in the prompt block header, e.g. 「家族」. Unique.
    pub name: String,
    /// Google calendar id, e.g. `…@group.calendar.google.com`.
    pub id: String,
    /// Agents that see this calendar. Empty (the default) = every agent;
    /// a list restricts it (for a future private calendar). Each name must
    /// be in `agents:`.
    #[serde(default)]
    pub agents: Vec<String>,

    /// A public-holiday calendar (e.g. Google's
    /// `zh-tw.taiwan#holiday@group.v.calendar.google.com`): refreshed daily,
    /// days off announced a week ahead, observances only in the full list.
    #[serde(default)]
    pub holidays: bool,
}

/// R30+ #5 — special dev/self-repair agent.
///
/// Same shape as a regular [`AgentSpec`] but lives in its own config
/// section so it never participates in normal routing. Triggered via
/// the `/dev` admin command. `auto_mode: true` plumbs the chosen
/// dispatcher's "skip all prompts" flag (claude
/// `--dangerously-skip-permissions`, codex `--full-auto`, gemini
/// `--yolo`) so the agent can actually self-modify without per-call
/// approval pings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevAgentSpec {
    /// Master switch. Omit → defaults to false at load time.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Filesystem path (absolute or relative to `KAGE_V3_DATA_DIR`).
    /// May point OUTSIDE the data dir — that's the point: dev agent
    /// can target `~/code/kage/` to fix kage itself.
    pub repo_path: PathBuf,
    /// Override dispatcher kind. `None` = inherit env (`KAGE_DISPATCHER`).
    #[serde(default)]
    pub dispatcher: Option<DispatcherKind>,
    /// Override model id. `None` = vendor default.
    #[serde(default)]
    pub model: Option<String>,
    /// Skip per-call approval prompts on the chosen dispatcher.
    /// Defaults to true (dev agent is by-design self-repair).
    #[serde(default = "default_true")]
    pub auto_mode: bool,
}

/// Role spec — maps a friendly name (`owner`, `partner`, `family_a`) to a
/// concrete chat ID + scope hints.
///
/// **Forum supergroup multi-user**: in a TG forum supergroup every member
/// shares the same `chat_id` (the negative group ID). To distinguish Owner
/// vs partner vs family member, also set `user_id` (Telegram user ID, what
/// `msg.from.id` returns). Resolution is two-pass:
///   1. exact match — `chat_id` AND `user_id` both equal the inbound message
///   2. fallback — `chat_id` matches AND `user_id` is `None` (catch-all)
///
/// For DM / single-user setups, leave `user_id` as `None`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoleSpec {
    /// Telegram chat ID for this role. Negative for groups/supergroups,
    /// positive for DMs.
    pub chat_id: i64,

    /// Optional Telegram user ID (`msg.from.id`). Required when multiple roles
    /// share the same `chat_id` (forum supergroup with many members). Leave
    /// `None` for DM or as a catch-all "anyone in this group" role.
    #[serde(default)]
    pub user_id: Option<i64>,

    /// Whether this role can address every agent.
    #[serde(default)]
    pub full_access: bool,

    /// Optional topic scopes — informational, used by router for keyword pre-filter.
    #[serde(default)]
    pub scope: Vec<String>,

    #[serde(default)]
    pub display_name: Option<String>,

    /// Optional Telegram `@username` (without the `@`). When set, kage
    /// agents can plain-text `@<username>` to ping the user even
    /// without parse_mode=HTML — TG auto-links bare @usernames. Useful
    /// as a fallback for clients that don't render entity links.
    #[serde(default)]
    pub username: Option<String>,
}

/// Agent registration entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSpec {
    /// Agent name (must be unique). Used as map key in code, surfaced in /admin.
    pub name: String,

    /// Filesystem path to this agent's repo (relative to `KAGE_V3_DATA_DIR`).
    pub repo_path: PathBuf,

    /// TG forum thread ID this agent owns. Inbound messages with this
    /// `message_thread_id` route directly to this agent (priority-1 routing).
    /// Zero is reserved for unset; validation enforces non-zero + uniqueness.
    /// `0` lets pre-supergroup configs deserialise but trips validation.
    #[serde(default)]
    pub thread_id: i64,

    /// Whether the agent should keep a long-lived session (Agent SDK).
    #[serde(default)]
    pub persistent_session: bool,

    /// Default reasoning/model effort tier for this agent (1..=5). Users can
    /// override per-message via the `/L<n>` prefix. See `bot::effort` for the
    /// per-dispatcher (model, args) mapping.
    #[serde(default = "default_effort_level")]
    pub default_effort: u8,

    /// R29: per-agent dispatcher selection. `None` (or omitted) = inherit
    /// from `$KAGE_DISPATCHER` env so legacy configs keep working. Set
    /// per agent for hetero-model deployments (e.g. supervisor on
    /// claude-opus, others on claude-sonnet, router on gemini).
    #[serde(default)]
    pub dispatcher: Option<DispatcherKind>,

    /// R29: vendor-specific model identifier passed to the chosen
    /// dispatcher. `None` = vendor default (claude default,
    /// gpt-5-mini, etc.). Examples:
    ///   - `claude-opus-4-7` (for `dispatcher: claude`)
    ///   - `gpt-5` (for `dispatcher: openai`)
    ///   - `gemini-2.5-flash` (for `dispatcher: gemini`)
    #[serde(default)]
    pub model: Option<String>,

    /// Routing hints (keywords + LLM classifier flag).
    #[serde(default)]
    pub routing: AgentRouting,

    /// Boundary spec — who can address, who must not see replies.
    pub boundary: BoundarySpec,
}

/// R29: which dispatcher backend powers a single agent. Mirrors the
/// `KAGE_DISPATCHER` env var so the same string set works in both
/// places. `kebab-case` keeps YAML readable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DispatcherKind {
    /// `claude --print` (Pro/Max subscription).
    Claude,
    /// `codex exec` (ChatGPT subscription).
    Codex,
    /// `codex` JSON-RPC app-server for persistent sessions + native
    /// streaming.
    CodexAppServer,
    /// `node bundle/gemini.js --prompt …` (Google OAuth).
    Gemini,
}

impl DispatcherKind {
    /// Every variant, in config order.
    ///
    /// The one list of kinds. Modules that need to sweep all of them use
    /// this rather than writing their own — three hand-kept copies is how
    /// `v0.0.125` ended up with four parallel vendor rosters. Guarded by
    /// `all_kinds_are_listed`, the same way `Vendor::ALL` is: the compiler
    /// cannot force a new variant into a const array, so a test does.
    pub const ALL: &'static [DispatcherKind] = &[
        DispatcherKind::Claude,
        DispatcherKind::Codex,
        DispatcherKind::CodexAppServer,
        DispatcherKind::Gemini,
    ];
}

fn default_effort_level() -> u8 {
    3
}

/// Per-agent routing configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentRouting {
    /// Keywords that strongly imply this agent.
    #[serde(default)]
    pub keywords: Vec<String>,

    /// Whether to include this agent as a candidate when LLM classifier runs.
    #[serde(default = "default_true")]
    pub llm_classifier: bool,
}

fn default_true() -> bool {
    true
}

/// Boundary spec — references role names defined in `Config::roles`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BoundarySpec {
    /// Roles that may address this agent. Empty list = no one (effectively disabled).
    #[serde(default)]
    pub allowed_roles: Vec<String>,

    /// Roles whose chat the agent must NEVER reply into.
    #[serde(default)]
    pub cannot_share_with: Vec<String>,

    /// Shared skills to list in the dispatch prompt. Omit to inherit
    /// `agent_defaults.allowed_skills`; use `[]` to disable shared skills.
    /// Each name refers to `<data_dir>/skills/<name>/SKILL.md`.
    #[serde(
        default,
        deserialize_with = "deserialize_explicit_skill_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub allowed_skills: Option<Vec<String>>,
}

// Keep the YAML list grammar for explicitly supplied values.
fn deserialize_explicit_skill_list<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::deserialize(deserializer).map(Some)
}

/// Kokoro (memory layer) config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KokoroConfig {
    /// Path to kokoro repo, relative to `KAGE_V3_DATA_DIR`. Default `./kokoro`.
    #[serde(default = "default_kokoro_path")]
    pub path: PathBuf,

    /// Cron expression for daily/weekly consolidation. Empty = disabled.
    #[serde(default)]
    pub consolidation_cron: Option<String>,

    /// Cron expression for graph rebuild. Empty = disabled.
    #[serde(default)]
    pub graph_rebuild_cron: Option<String>,

    #[serde(default = "default_true")]
    pub origin_field_required: bool,
}

fn default_kokoro_path() -> PathBuf {
    PathBuf::from("./kokoro")
}

/// Routing config (LLM models + thresholds + fallback agent).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingConfig {
    /// Model name for fast classifier (e.g. `gpt-5-mini`).
    pub classifier_model: String,

    /// Model name for second-pass reviewer (e.g. `o3`).
    pub reviewer_model: String,

    /// Confidence ≥ this → dispatch to top candidate.
    #[serde(default = "default_high")]
    pub confidence_high: f32,

    /// Confidence ≥ this but < high → dispatch with caveat / dual-review.
    #[serde(default = "default_medium")]
    pub confidence_medium: f32,

    /// Agent name to fall back to when no other agent matches.
    pub fallback_agent: String,

    /// Optional active orchestrator. When set, messages with no `thread_id`
    /// (i.e. arrived via General forum topic / DM) route DIRECTLY to this
    /// agent — keyword and LLM classifier are skipped. The supervisor agent
    /// itself decides whether to handle or delegate. None = legacy behaviour
    /// (keyword → classifier → fallback).
    #[serde(default)]
    pub supervisor_agent: Option<String>,

    /// When `true` AND a cross_domain request originates from the
    /// `supervisor_agent`, the boundary check is skipped and access is
    /// always granted (audit still records the privileged grant). Lets the
    /// supervisor read every agent's memory to do structural review /
    /// promote planning without being listed in every `allowed_roles`.
    /// Defaults to false — opt-in privilege.
    #[serde(default)]
    pub cross_domain_unrestricted: bool,

    #[serde(default = "default_debounce_seconds")]
    pub debounce_seconds: u64,
}

#[cfg(test)]
mod main_agent_tests {
    use super::*;

    fn routing(supervisor: Option<&str>) -> RoutingConfig {
        serde_yaml::from_str(&format!(
            "classifier_model: a\nreviewer_model: b\nfallback_agent: Kitchen\n{}",
            supervisor.map(|s| format!("supervisor_agent: {s}\n")).unwrap_or_default()
        ))
        .unwrap()
    }

    #[test]
    fn the_supervisor_is_the_main_agent_when_set() {
        assert_eq!(routing(Some("Hub")).main_agent(), "Hub");
    }

    #[test]
    fn the_fallback_agent_is_the_main_agent_when_no_supervisor() {
        assert_eq!(routing(None).main_agent(), "Kitchen");
    }
}

impl RoutingConfig {
    /// The instance's main agent: `supervisor_agent` when set, otherwise
    /// `fallback_agent`. Every default or prompt that needs "the main agent"
    /// must come from here rather than from a literal name.
    pub fn main_agent(&self) -> &str {
        self.supervisor_agent.as_deref().unwrap_or(&self.fallback_agent)
    }
}

fn default_high() -> f32 {
    0.85
}
fn default_medium() -> f32 {
    0.60
}
fn default_debounce_seconds() -> u64 {
    5
}

/// Reviewer config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewerConfig {
    /// Path to PII patterns YAML, relative to `KAGE_V3_DATA_DIR`.
    pub pii_patterns_file: PathBuf,

    /// Whether to run a second LLM-based review pass (off by default — costs tokens).
    #[serde(default)]
    pub llm_review_enabled: bool,

    /// Categories that escalate to BLOCK verdict.
    #[serde(default)]
    pub blocking_categories: Vec<String>,
}

/// Audit log config.
///
/// **5/12 校正**：retention 全 forever，無自動清理。Framework 內 audit dir
/// 無刪除 API；唯一刪除路徑是 `/admin → 清理 audit` 二次確認。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuditConfig {
    /// Optional override of audit dir path (default `./audit` under data dir).
    #[serde(default)]
    pub path: Option<PathBuf>,
}

/// Admin command config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminConfig {
    /// Command prefix (default `/admin`).
    #[serde(default = "default_admin_prefix")]
    pub command_prefix: String,

    /// Whitelist of action names enabled in the menu (e.g. `add_agent`,
    /// `reload_config`, `restart`, `status`, `audit_summary`).
    #[serde(default)]
    pub enabled_actions: Vec<String>,
}

fn default_admin_prefix() -> String {
    "/admin".into()
}

#[cfg(test)]
mod dispatcher_kind_tests {
    use super::DispatcherKind;

    /// `DispatcherKind::ALL` is hand-written, so it needs the same guard
    /// `Vendor::ALL` has — the compiler forces a new variant into every
    /// `match`, but not into a const array.
    #[test]
    fn all_kinds_are_listed() {
        // 窮盡 match：新增 DispatcherKind 會讓這裡編不過。
        fn assert_covered(k: DispatcherKind) -> u8 {
            match k {
                DispatcherKind::Claude => 0,
                DispatcherKind::Codex => 1,
                DispatcherKind::CodexAppServer => 2,
                DispatcherKind::Gemini => 3,
            }
        }
        assert_eq!(
            DispatcherKind::ALL.len(),
            4,
            "新增 DispatcherKind 之後也要加進 DispatcherKind::ALL，否則每一條掃描所有廠商的程式碼都會安靜地漏掉它"
        );
        let mut seen: Vec<u8> = DispatcherKind::ALL.iter().map(|k| assert_covered(*k)).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(
            seen.len(),
            DispatcherKind::ALL.len(),
            "DispatcherKind::ALL 有重複"
        );
    }
}
