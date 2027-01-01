
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, Command};
use tokio::time::timeout;
use tracing::{info, warn};

use crate::bot::vendor::Vendor;
use crate::config::DispatcherKind;
use crate::agents::LoadedAgent;
use crate::bot::dispatcher::{AgentDispatcher, AgentResponse, DispatchError, StreamingHandle};
use crate::bot::effort::EffortLevel;

pub(crate) fn effort_to_claude(level: EffortLevel) -> &'static str {
    match level {
        EffortLevel::L1 => "low",
        EffortLevel::L2 => "medium",
        EffortLevel::L3 => "high",
        EffortLevel::L4 => "xhigh",
        EffortLevel::L5 => "max",
    }
}

/// Does this claude-CLI failure text look like an expired / missing login?
/// Matched case-insensitively against whichever stream carried the message.
/// Kept deliberately narrow — a false positive would tell Owner to re-login
/// when the real fault is elsewhere, which is worse than the generic text.
fn looks_like_auth_failure(text: &str) -> bool {
    let t = text.to_lowercase();
    [
        "/login",
        "log in",
        "login",
        "authentication",
        "unauthorized",
        "oauth token",
        "oauth session",
        "invalid api key",
        "credentials",
    ]
    .iter()
    .any(|needle| t.contains(needle))
}

pub fn detect_stale_resume(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        line.to_lowercase().contains("no conversation found with session id")
            && serde_json::from_str::<serde_json::Value>(line).is_err()
    })
}

/// Marker prefix carried in the [`DispatchError::Backend`] message so the
/// retry layer can recognise the stale case and immediately retry — by then
/// the session file is already cleared, so `dispatch_inner`'s fresh read of
/// the persisted id starts a new session.
pub const STALE_RESUME_MSG_PREFIX: &str = "stale claude session:";

pub fn looks_like_transient_server_error(text: &str) -> bool {
    let t = text.to_lowercase();
    ["529", "overloaded", "502 bad gateway", "503", "service unavailable", "server-side issue"]
        .iter()
        .any(|needle| t.contains(needle))
}

/// How long to wait before the single retry of a transient failure. Short: the
/// original attempt has usually already burned minutes, and 529s clear fast.
pub const TRANSIENT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(8);

pub fn detect_rate_limit(stdout: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    let status = value.get("api_error_status")?.as_u64()?;
    if status != 429 {
        return None;
    }
    Some(
        value
            .get("result")
            .and_then(|r| r.as_str())
            .unwrap_or("(vendor gave no explanation)")
            .to_string(),
    )
}

/// Pass a limit event on to the board that warns before a limit is reached.
/// An answer counts as "clear" with no limit named: with extra usage on, a
/// `rejected` limit is followed by an answer and no further limit event, and
/// the model is plainly not refusing. Every other event is ignored.
fn note_usage_limit(
    board: &crate::bot::usage_limit::Board,
    model: Option<&str>,
    event: &crate::bot::claude_stream::ClaudeEvent,
) {
    use crate::bot::claude_stream::{ClaudeEvent, limit_state};
    let (state, limit_type, resets_at) = match event {
        ClaudeEvent::RateLimit { status, limit_type, resets_at, .. } => {
            (limit_state(status), limit_type.clone(), *resets_at)
        }
        ClaudeEvent::Final { is_error: false, .. } => {
            (Some(crate::bot::usage_limit::LimitState::Clear), String::new(), None)
        }
        _ => return,
    };
    let Some(state) = state else { return };
    let report = crate::bot::usage_limit::Report {
        vendor: Vendor::Claude.key().to_string(),
        model: model.map(str::to_string),
        state,
        limit_type,
        resets_at,
    };
    board.note(report, chrono::Utc::now());
}

/// The error for a turn claude refused because a usage limit was reached.
fn usage_refused(agent: &str, refusal: crate::bot::claude_stream::UsageRefusal) -> DispatchError {
    warn!(
        target: "kage::dispatch",
        agent = %agent,
        vendor = "claude",
        resets_at = ?refusal.resets_at,
        detail = %refusal.raw,
        "vendor usage limit"
    );
    DispatchError::RateLimited {
        agent: agent.to_string(),
        vendor: Vendor::Claude.key().to_string(),
        // From the limit event only. The sentence states a time too, but
        // parsing it would be the string-matching this design rejects.
        retry_at: refusal.resets_at.and_then(|at| chrono::DateTime::from_timestamp(at, 0)),
        raw: refusal.raw,
    }
}

pub(crate) const AUTH_EXPIRED_HINT: &str =
    "🔑 claude 登入已過期或失效 — 請在 Telegram 執行 /modelauth，選 Claude 後完成重新登入，\
     然後再試一次。（原始訊息：不重複貼出，避免洩漏 token）";

/// Operator-facing message when the stream reports a category that no
/// retry can fix (`category_is_fatal`). The child has already been killed
/// by the time this is built; say what to press, not what happened.
pub fn describe_fatal_upstream(category: &str, status: Option<u64>) -> String {
    let code = status
        .map(|s| format!("HTTP {s}"))
        .unwrap_or_else(|| "無狀態碼".to_string());
    match category {
        "authentication_failed" => AUTH_EXPIRED_HINT.to_string(),
        "billing_error" => format!(
            "💳 Anthropic 回報帳務錯誤（billing_error，{code}）— 訂閱或額度狀態有問題，\
             請到 claude.ai 檢查；kage 已停止重試。"
        ),
        "model_not_found" => format!(
            "🧭 這個模型不存在或無權使用（model_not_found，{code}）— 請用 /model 換一個；\
             kage 已停止重試。"
        ),
        other => format!(
            "✋ claude 回報無法靠重試解決的錯誤（{other}，{code}）— kage 已停止重試，\
             請查 journalctl -u kage。"
        ),
    }
}

pub fn describe_cli_failure(code: Option<i32>, stdout: &str, stderr: &str) -> String {
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };

    if looks_like_transient_server_error(detail) {
        return "🌐 Anthropic 伺服器暫時過載（529 / 5xx）— 這不是你的問題，也不是 kage 壞了。\
                kage 已經自動重試過一次仍未成功，稍後再問一次即可。"
            .to_string();
    }

    if looks_like_auth_failure(detail) {
        return AUTH_EXPIRED_HINT.to_string();
    }

    let code = code.map(|c| c.to_string()).unwrap_or_else(|| "?".into());
    if detail.is_empty() {
        // Nothing on either stream — say so explicitly instead of emitting a
        // dangling "exited with 1:" that reads like a truncated log line.
        format!("claude exited with {code}（stdout/stderr 都是空的）")
    } else {
        format!("claude exited with {code}: {detail}")
    }
}

/// Drain a streaming Claude child's stderr without letting an unbounded vendor
/// diagnostic consume memory.
///
/// Draining must happen concurrently with stdout: once the OS pipe fills,
/// Claude blocks before it can close stdout, while kage waits forever for the
/// close. We retain only the first 64 KiB for actionable errors but continue
/// reading everything so the child can always exit.
async fn drain_claude_stderr(mut stderr: ChildStderr) -> String {
    const MAX_CAPTURE: usize = 64 * 1024;
    let mut capture = Vec::with_capacity(MAX_CAPTURE);
    let mut chunk = [0_u8; 4096];
    loop {
        let Ok(read) = stderr.read(&mut chunk).await else {
            break;
        };
        if read == 0 {
            break;
        }
        if capture.len() < MAX_CAPTURE {
            let keep = read.min(MAX_CAPTURE - capture.len());
            capture.extend_from_slice(&chunk[..keep]);
        }
    }
    String::from_utf8_lossy(&capture).into_owned()
}

/// Legacy marker file the old `-c`-based mechanism wrote under an agent's
/// `repo_path`. The explicit-`--resume`-id mechanism no longer reads or
/// writes it; we best-effort delete a stray one after a fresh persistent
/// turn succeeds (one-time cleanup — its absence is not an error).
const LEGACY_CLAUDE_SESSION_MARKER: &str =
    crate::kokoro::repo_files::LEGACY_CLAUDE_SESSION_MARKER.rel;

/// Environment variable the claude CLI reads for how long `-p` waits for
/// background subagents after the last turn (default 600000 ms). kage sets it
/// to [`crate::bot::turn_control::background_ceiling`], longer than the turn
/// may run, so the CLI does not give up before kage's own turn control does.
pub const BG_WAIT_CEILING_ENV: &str = "CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS";

/// Log and word the end of a turn that left `n` background subagents without
/// a report: one `kage::turn` line, and the plain-language tail on the reply.
/// `n == 0` returns the reply untouched.
fn subagent_wait_tail(agent: &str, n: u32, reply: String) -> String {
    if n == 0 {
        return reply;
    }
    warn!(
        target: "kage::turn",
        agent = %agent,
        unreported_subagents = n,
        "turn ended with background subagents that never reported back"
    );
    format!("{reply}{}", crate::bot::claude_stream::subagent_wait_tail(n))
}

pub const DEFAULT_PERMISSION_MODE: &str = "auto";

/// The escape hatch back to the old behaviour, for the `.env` override.
/// Named here so the test that documents the revert path cannot drift from
/// what the CLI actually accepts.
pub const BYPASS_PERMISSION_MODE: &str = "bypassPermissions";

/// Dispatcher that spawns the local `claude` CLI for each turn.
pub struct ClaudeCliDispatcher {
    /// Path to the `claude` binary (or just `"claude"` if on PATH).
    pub binary: PathBuf,
    /// Optional model alias (`opus`, `sonnet`, `haiku`) or full name. `None` =
    /// CLI default.
    pub model: Option<String>,
    /// Per-call timeout. Default [`Vendor::turn_limit`] (override via
    /// `CLAUDE_TIMEOUT_SECS`).
    pub call_timeout: Duration,
    pub permission_mode: String,
    /// Optional `--settings <file-or-json>` layered onto every claude spawn
    /// (override via `CLAUDE_SETTINGS`, see main.rs). The operator's primary
    /// use: disable user-scope plugins for kage's subprocesses. User-scope
    /// `enabledPlugins` apply to EVERY claude process this user starts, so a
    /// channel plugin (e.g. a Telegram long-poller) would be spawned by each
    /// kage dispatch and steal the channel token from the operator's own
    /// interactive session — Telegram allows exactly one getUpdates consumer
    /// per token, and the plugin kills the previous holder on startup. A
    /// settings overlay with `{"enabledPlugins": {"<plugin>": false}}` keeps
    /// kage's turns plugin-free without touching the operator's session.
    pub settings: Option<String>,
    /// Directory where kage persists each persistent agent's claude
    /// `session_id` (one file per agent, `<agent-name>.txt`). `None` = no
    /// dir configured (tests, or create failed) → persistent turns can't
    /// `--resume` and always start fresh. This per-agent-name keying is the
    /// fix for the CWD-collision leak (see the module doc): the id is bound
    /// to the agent, never inferred from the process directory.
    pub sessions_persist_dir: Option<PathBuf>,
    pub roles: std::collections::HashMap<String, crate::config::RoleSpec>,
    /// Name of the instance's main agent (`RoutingConfig::main_agent`), which
    /// the shared cross-domain rule tells every other agent to ask. Always set
    /// from config in production; empty only in bare test setups.
    pub main_agent: String,
    /// Where limit warnings go and where the input line about them comes from.
    /// The process-wide board, except in tests.
    pub usage_board: &'static crate::bot::usage_limit::Board,
}

impl ClaudeCliDispatcher {
    /// Build with defaults — `claude` from PATH, no model override, the shared
    /// turn limit.
    pub fn new() -> Self {
        Self {
            binary: PathBuf::from("claude"),
            model: None,
            call_timeout: Vendor::turn_limit(DispatcherKind::Claude),
            permission_mode: DEFAULT_PERMISSION_MODE.to_string(),
            settings: None,
            sessions_persist_dir: None,
            roles: std::collections::HashMap::new(),
            main_agent: String::new(),
            usage_board: crate::bot::usage_limit::global(),
        }
    }

    /// Set the instance's main agent name (see [`Self::main_agent`]).
    pub fn with_main_agent(mut self, main_agent: impl Into<String>) -> Self {
        self.main_agent = main_agent.into();
        self
    }

    pub fn with_roles(
        mut self,
        roles: std::collections::HashMap<String, crate::config::RoleSpec>,
    ) -> Self {
        self.roles = roles;
        self
    }

    /// Override the binary path.
    pub fn with_binary(mut self, path: impl Into<PathBuf>) -> Self {
        self.binary = path.into();
        self
    }

    /// Override the model.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Override the timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.call_timeout = t;
        self
    }

    /// Override the permission mode. See [`Self::permission_mode`].
    ///
    /// Empty string is ignored so an accidentally-blank env var falls back to
    /// the default rather than spawning `claude --permission-mode ""`.
    pub fn with_permission_mode(mut self, mode: impl Into<String>) -> Self {
        let mode = mode.into();
        if !mode.trim().is_empty() {
            self.permission_mode = mode;
        }
        self
    }

    /// Layer a settings file / JSON string onto every claude spawn (the
    /// CLI's `--settings` flag). See [`Self::settings`] for why.
    pub fn with_settings(mut self, settings: impl Into<String>) -> Self {
        self.settings = Some(settings.into());
        self
    }

    /// Enable per-agent claude `session_id` persistence (the `--resume`
    /// mechanism). Without it, every persistent turn starts a fresh session.
    /// Create the dir up-front; on failure, warn and stay disabled so a
    /// broken data dir degrades to fresh-session behaviour instead of
    /// crashing. Mirrors codex-app-server's `with_threads_persist_dir`.
    pub fn with_sessions_persist_dir(mut self, dir: PathBuf) -> Self {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            warn!(
                target: "kage::dispatch",
                error = %e,
                dir = %dir.display(),
                "failed to create claude sessions persist dir — --resume disabled"
            );
        } else {
            self.sessions_persist_dir = Some(dir);
        }
        self
    }

    /// Path of `agent`'s persisted session-id file, or `None` when no
    /// persist dir is configured.
    fn session_file_path(&self, agent_name: &str) -> Option<PathBuf> {
        self.sessions_persist_dir
            .as_ref()
            .map(|d| d.join(format!("{agent_name}.txt")))
    }

    fn base_command(
        &self,
        agent: &LoadedAgent,
        system_prompt: &str,
        output_format: &str,
    ) -> Command {
        let mut cmd = Command::new(&self.binary);
        Vendor::stamp_author(&mut cmd, DispatcherKind::Claude);
        // A dropped handle (aborted stream, cancelled turn) must not leave the
        // CLI running on its own.
        cmd.kill_on_drop(true);
        cmd.current_dir(&agent.handle.repo_path)
            .arg("--print")
            .arg("--input-format")
            .arg("text")
            .arg("--output-format")
            .arg(output_format)
            .arg("--permission-mode")
            .arg(&self.permission_mode)
            // Merge lock: the CLI refuses these itself, whatever the mode
            // above is. The flag takes every value up to the next flag, so it
            // sits between two of them.
            .arg("--disallowedTools")
            .args(crate::bot::merge_lock::deny_rules_for_bash_tool())
            .arg("--system-prompt")
            .arg(system_prompt);
        // `claude -p` gives up on background subagents 10 minutes after the
        // last turn and exits, taking their work with it. kage's own turn
        // control (idle check, stop button) is the real limit, so move the
        // CLI's ceiling out of its way — but keep one, so a turn nobody
        // watches still ends.
        let limit = crate::bot::turn_control::limit_or(self.call_timeout);
        cmd.env(BG_WAIT_CEILING_ENV, crate::bot::turn_control::background_ceiling(limit).as_millis().to_string());
        cmd
    }

    /// Read `agent`'s persisted claude `session_id`. `None` when no persist
    /// dir is set, the file is missing (first turn ever), or it's empty.
    fn read_persisted_session(&self, agent_name: &str) -> Option<String> {
        let path = self.session_file_path(agent_name)?;
        match std::fs::read_to_string(&path) {
            Ok(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            Err(_) => None,
        }
    }

    /// Overwrite `agent`'s persisted claude `session_id`. Best-effort — a
    /// write failure only means the next turn starts fresh (annoying, safe).
    /// No-op when no persist dir is configured.
    fn write_persisted_session(&self, agent_name: &str, session_id: &str) {
        let Some(path) = self.session_file_path(agent_name) else {
            return;
        };
        if let Err(e) = std::fs::write(&path, session_id) {
            warn!(
                target: "kage::dispatch",
                error = %e,
                agent = agent_name,
                path = %path.display(),
                "failed to persist claude session_id — next turn will start fresh"
            );
        }
    }

    /// Delete `agent`'s persisted session-id file so the next turn starts a
    /// fresh session. Best-effort; a missing file is not an error. No-op
    /// when no persist dir is configured.
    fn remove_persisted_session(&self, agent_name: &str) {
        if let Some(path) = self.session_file_path(agent_name) {
            let _ = std::fs::remove_file(&path);
        }
    }

    fn build_system_prompt(&self, agent: &LoadedAgent, source_role: &str) -> String {
        let mut s = crate::bot::startup_context::build_memory_grounding(
            &agent.handle.repo_path,
            &agent.handle.name,
            &self.main_agent,
        );
        s.push_str(&format!(
            "You are talking to a user with role {source_role:?}.\n"
        ));
        s.push_str(
            "Reply in the same language the user uses. Be concise. \
             Do not invent facts. If you do not know, say so.\n\n",
        );
        s
    }

    /// Core dispatch shared by [`AgentDispatcher::dispatch_with_effort`]
    /// (`ephemeral = false`) and [`AgentDispatcher::dispatch_ephemeral`]
    /// (`ephemeral = true`). The only behavioural difference is the session
    /// handling, decided purely by [`decide_session_args`]: an ephemeral
    /// (cron single-shot) turn is always stateless — it never adds
    /// `--resume`, always adds `--no-session-persistence`, and never
    /// persists a session id — so background jobs cannot resume or pollute
    /// the agent's live conversation session.
    /// Run a turn, retrying **once** when the backend reports a temporary
    /// server-side failure.
    ///
    /// Wrapped around `dispatch_inner` rather than woven into it, so the retry
    /// cannot interact with session-id persistence, prompt building, or any of
    /// the other logic in that function — a second attempt is simply a second
    /// call, indistinguishable from the user asking again.
    ///
    /// One retry only: if the backend is still overloaded 8 seconds later, more
    /// attempts just hold the per-thread lock longer while everything else the
    /// user sent queues up behind it.
    async fn dispatch_retrying_transient(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
        ephemeral: bool,
    ) -> Result<AgentResponse, DispatchError> {
        match self
            .dispatch_inner(agent, source_role, text, effort, ephemeral)
            .await
        {
            Err(DispatchError::Backend { agent: name, message })
                if message.starts_with(STALE_RESUME_MSG_PREFIX) =>
            {
                warn!(
                    target: "kage::dispatch",
                    agent = %name,
                    "stale claude session cleared — retrying once with a fresh session"
                );
                self.dispatch_inner(agent, source_role, text, effort, ephemeral)
                    .await
            }
            Err(DispatchError::Backend { agent: name, message })
                if looks_like_transient_server_error(&message) =>
            {
                warn!(
                    target: "kage::dispatch",
                    agent = %name,
                    delay_secs = TRANSIENT_RETRY_DELAY.as_secs(),
                    "transient backend error — retrying once"
                );
                tokio::time::sleep(TRANSIENT_RETRY_DELAY).await;
                match self.dispatch_inner(agent, source_role, text, effort, ephemeral).await {
                    Err(DispatchError::Backend { agent, message })
                        if looks_like_transient_server_error(&message) =>
                    {
                        // Preserve the final overload classification after the
                        // existing single retry. Callers must not retry again.
                        Err(DispatchError::UpstreamBusy {
                            agent, vendor: "claude".into(), category: "server_error".into(),
                            attempts: 2, status: None,
                        })
                    }
                    other => other,
                }
            }
            other => other,
        }
    }

    async fn dispatch_inner(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
        ephemeral: bool,
    ) -> Result<AgentResponse, DispatchError> {
        let system_prompt = self.build_system_prompt(agent, source_role);

        // Read this agent's own persisted session id (keyed by agent NAME,
        // never inferred from CWD — that's the whole point of the fix).
        let persisted_id = self.read_persisted_session(&agent.handle.name);
        let session =
            decide_session_args(agent.persistent_session, persisted_id.is_some(), ephemeral);

        let mut cmd = self.base_command(agent, &system_prompt, "stream-json");
        cmd.arg("--verbose");
        let partial = crate::bot::partial_output::PartialLog::open(&agent.handle.name);
        let usage_started = std::time::Instant::now();

        match session {
            // Resume this agent's own prior session by explicit id. The id
            // comes from disk keyed by agent name, so unlike `-c` it can't
            // be hijacked by another agent whose CWD collides in
            // ~/.claude/projects. `Resume` is only produced when
            // `persisted_id` is `Some`, so the flag always gets an id.
            SessionArgs::Resume => {
                if let Some(id) = &persisted_id {
                    cmd.arg("--resume").arg(id);
                }
            }
            // Throwaway turn — never write the session to disk.
            SessionArgs::NoPersistence => {
                cmd.arg("--no-session-persistence");
            }
            // First persistent turn: plain `claude --print` so claude
            // creates and saves a fresh session AND reports its id in the
            // JSON envelope; we capture that id below and persist it, so the
            // next turn resumes via `--resume <id>`.
            SessionArgs::FreshPersistent => {}
        }

        if let Some(model) = &self.model {
            cmd.arg("--model").arg(model);
        }

        // Settings overlay — primarily to disable user-scope plugins for
        // kage's subprocesses (see the `settings` field doc for the channel
        // token-steal this prevents).
        if let Some(settings) = &self.settings {
            cmd.arg("--settings").arg(settings);
        }

        // Adaptive-thinking depth — kage L1-5 → claude `--effort`
        // (low/medium/high/xhigh/max). Replaces the deprecated budget_tokens.
        cmd.arg("--effort").arg(effort_to_claude(effort));

        let turn_input = format!(
            "{}\n{}{}",
            crate::bot::startup_context::build_requester_line(&self.roles, source_role),
            self.usage_board.input_lines(Vendor::Claude, chrono::Utc::now()),
            text
        );

        // The user message goes via stdin to avoid arg-length / shell-quoting
        // hazards (TG messages can have newlines, emoji, quotes, …).
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        crate::bot::turn_control::check(&agent.handle.name)?;
        let mut child = cmd.spawn().map_err(|e| DispatchError::Backend {
            agent: agent.handle.name.clone(),
            message: format!("spawn claude: {e}"),
        })?;

        // Pipe the user message into stdin then close it.
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(turn_input.as_bytes())
                .await
                .map_err(|e| DispatchError::Backend {
                    agent: agent.handle.name.clone(),
                    message: format!("write stdin: {e}"),
                })?;
            // dropping stdin closes it
        }

        let mut output = match crate::bot::proc_tree::wait_or_kill_tree(
            child,
            crate::bot::turn_control::limit_or(self.call_timeout),
            &agent.handle.name,
            {
                let log_tee = partial.clone().map(crate::bot::partial_output::claude_stream_json_tee);
                // A scheduled turn may send finished pieces mid-turn
                // (`bot::midway`); only an ephemeral turn that has an outlet.
                match ephemeral.then(crate::bot::midway::current_outlet).flatten() {
                    Some(outlet) => Some(crate::bot::midway::both(log_tee, crate::bot::midway::claude_midway_tee(outlet))),
                    None => log_tee,
                }
            },
            crate::bot::vendor::Vendor::batch_activity(crate::config::DispatcherKind::Claude),
        )
        .await
        {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                return Err(DispatchError::Backend {
                    agent: agent.handle.name.clone(),
                    message: format!("subprocess wait: {e}"),
                });
            }
            Err(()) => {
                return Err(crate::bot::turn_control::stop_error(&agent.handle.name));
            }
        };
        let terminal_api_error =
            crate::bot::claude_stream::fatal_api_error(&String::from_utf8_lossy(&output.stdout));
        // The limit events are on lines of their own, gone after the cut too.
        let mut usage_limit = crate::bot::claude_stream::UsageLimitWatch::default();
        for event in String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(crate::bot::claude_stream::parse_event)
        {
            usage_limit.observe(&event);
            note_usage_limit(self.usage_board, self.model.as_deref(), &event);
        }
        let mut meter = crate::usage::ClaudeTurn::default();
        output.stdout = crate::bot::partial_output::claude_envelope_from_stream_metered(&output.stdout, &mut meter);

        // PR-G: one usage line per finished turn — BEFORE the exit-code
        // branch, so a turn that burned tokens and then failed (turn limit,
        // API error: claude still prints a result line with usage) is
        // counted too (review round 2).
        record_json_usage(
            &agent.handle.name,
            &String::from_utf8_lossy(&output.stdout),
            usage_started,
            meter,
            session == SessionArgs::Resume,
        );

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            // If we tried `--resume` and the saved session was wiped (e.g.
            // user ran `claude --clear` or rotated machines), drop the
            // persisted id so the next call starts a fresh persistent
            // session instead of looping on a missing-resume error.
            if session == SessionArgs::Resume {
                self.remove_persisted_session(&agent.handle.name);
                warn!(
                    target: "kage::dispatch",
                    agent = %agent.handle.name,
                    "claude --resume failed; cleared persisted session id so next call starts fresh"
                );
            }
            // claude writes its errors to stdout (see `describe_cli_failure`),
            // so both streams must be considered or the reason is lost.
            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            if detect_stale_resume(&stdout) {
                // Session file already cleared just above (Resume branch).
                // Use the marker message so the retry layer runs the turn
                // again — fresh, since the persisted id is gone.
                return Err(DispatchError::Backend {
                    agent: agent.handle.name.clone(),
                    message: format!(
                        "{STALE_RESUME_MSG_PREFIX} resumed conversation no longer exists; \
                         session id cleared"
                    ),
                });
            }
            if let Some(refusal) = usage_limit.refusal(true) {
                return Err(usage_refused(&agent.handle.name, refusal));
            }
            // A 429 with no limit event beside it.
            if let Some(raw) = detect_rate_limit(&stdout) {
                let refusal = crate::bot::claude_stream::UsageRefusal { resets_at: None, raw };
                return Err(usage_refused(&agent.handle.name, refusal));
            }
            // Structure before prose: the CLI's own category for what the
            // turn ended on wins over grepping the whole stdout for words.
            if let Some((category, status)) = terminal_api_error {
                return Err(DispatchError::Backend {
                    agent: agent.handle.name.clone(),
                    message: describe_fatal_upstream(&category, status),
                });
            }
            return Err(DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: describe_cli_failure(output.status.code(), &stdout, &stderr),
            });
        }

        let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
        // The CLI can print the stale-resume line and still exit 0 — catch it
        // BEFORE trying to parse an envelope that was never emitted.
        if detect_stale_resume(&raw) {
            self.remove_persisted_session(&agent.handle.name);
            warn!(
                target: "kage::dispatch",
                agent = %agent.handle.name,
                "claude --resume (exit 0) reported a missing conversation; \
                 cleared the stale session id, a fresh-session retry follows"
            );
            return Err(DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: format!(
                    "{STALE_RESUME_MSG_PREFIX} resumed conversation no longer exists; \
                     session id cleared"
                ),
            });
        }
        if raw.is_empty() {
            warn!(target: "kage::dispatch", agent = %agent.handle.name, "claude returned empty stdout");
            return Err(DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: "claude returned empty response".into(),
            });
        }

        // R22: parse claude's `--output-format json` envelope so we can
        // surface the actual model that answered in the reply tag. Shape
        // observed via `echo X | claude --print --output-format json`:
        //   { "result": "...", "modelUsage": {"claude-opus-4-7[1m]": {...}}, ... }
        let parsed: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                warn!(target: "kage::dispatch", agent = %agent.handle.name, error = %e, "claude json parse failed; treating stdout as plain text");
                // Fallback: pre-R22 behavior, raw stdout is the reply.
                if let Some(p) = &partial {
                    p.finish_ok();
                }
                return Ok(AgentResponse {
                    text: raw,
                    actual_model: None,
                });
            }
        };

        let reply = parsed
            .get("result")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if reply.is_empty() {
            return Err(DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: "claude returned empty `result` field".into(),
            });
        }
        let actual_model = parsed
            .get("modelUsage")
            .and_then(crate::bot::claude_stream::pick_answering_model);

        // Persist the session id for any persistent (non-ephemeral) turn —
        // both the first FreshPersistent turn AND every later Resume turn.
        // We OVERWRITE with the id claude just returned: idempotent under the
        // observed same-id `--resume` semantics, and forward-safe if a future
        // claude build ever forks a new id per resume (without this overwrite
        // a fork would silently strand every turn after the first).
        // NoPersistence turns (ephemeral or non-persistent agents) are
        // excluded, so cron / throwaway turns never write a session file.
        if matches!(session, SessionArgs::Resume | SessionArgs::FreshPersistent) {
            match parse_session_id(&raw) {
                Some(id) => self.write_persisted_session(&agent.handle.name, &id),
                None => warn!(
                    target: "kage::dispatch",
                    agent = %agent.handle.name,
                    "claude response had no session_id; keeping prior id (next turn may start fresh)"
                ),
            }
        }

        // One-time cleanup: a fresh persistent turn means we're on the new
        // explicit-id mechanism, so best-effort delete any stray legacy
        // `.claude-session-marker` left by the old `-c` mechanism. Absence is
        // fine — this is not required to exist.
        if session == SessionArgs::FreshPersistent {
            let legacy = agent
                .handle
                .repo_path
                .join(LEGACY_CLAUDE_SESSION_MARKER);
            if legacy.exists() && std::fs::remove_file(&legacy).is_ok() {
                info!(
                    target: "kage::dispatch",
                    agent = %agent.handle.name,
                    "removed legacy .claude-session-marker (migrated to explicit --resume id)"
                );
            }
        }

        if let Some(p) = &partial {
            p.finish_ok();
        }
        let unreported = parsed
            .get("subagent_stats")
            .map(crate::bot::claude_stream::unreported_subagents)
            .unwrap_or(0);
        let reply = subagent_wait_tail(&agent.handle.name, unreported, reply);
        Ok(AgentResponse {
            text: reply,
            actual_model,
        })
    }
}

/// Extract claude's `session_id` from a `--output-format json` envelope.
/// Pure (no I/O) so it's unit-testable. Returns `None` on JSON-parse
/// failure or a missing / empty / non-string `session_id`.
fn parse_session_id(raw: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let id = v.get("session_id")?.as_str()?.trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

/// Which session-related CLI flags a single claude dispatch should add.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionArgs {
    /// `--resume <id>` — resume the agent's own saved session by its
    /// explicit persisted id (id supplied separately in `dispatch_inner`).
    Resume,
    /// `--no-session-persistence` — throwaway turn, never written to disk.
    NoPersistence,
    /// Plain `claude --print` — first persistent turn; claude saves a fresh
    /// session whose id we persist so a later `Resume` turn continues it.
    FreshPersistent,
}

/// Decide the session flags purely from the three inputs so the branching is
/// unit-testable without spawning a subprocess. `ephemeral` (a cron
/// single-shot turn) always forces [`SessionArgs::NoPersistence`] — never
/// resume, never persist — regardless of the agent's `persistent_session`
/// setting, so background jobs stay isolated from the live conversation.
/// `persisted_id_exists` is whether kage already has a saved `session_id`
/// for this agent on disk (was the `-c` marker's existence pre-fix).
fn decide_session_args(
    persistent_session: bool,
    persisted_id_exists: bool,
    ephemeral: bool,
) -> SessionArgs {
    if ephemeral {
        SessionArgs::NoPersistence
    } else if persistent_session && persisted_id_exists {
        SessionArgs::Resume
    } else if !persistent_session {
        SessionArgs::NoPersistence
    } else {
        SessionArgs::FreshPersistent
    }
}

/// Translate Claude's tool names into the shared progress vocabulary. The
/// scratchpad should describe the kind of work without knowing which backend
/// produced it; unknown and MCP/plugin tools keep their native short name.
fn claude_tool_phase(name: &str) -> crate::bot::dispatcher::PhaseEvent {
    use crate::bot::dispatcher::PhaseEvent;
    match name {
        "Bash" | "Shell" | "Exec" => PhaseEvent::RunningCommand(name.to_string()),
        "Read" | "Glob" | "Grep" => PhaseEvent::ReadingFile(name.to_string()),
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            PhaseEvent::WritingFile(name.to_string())
        }
        "WebSearch" | "WebFetch" => PhaseEvent::WebSearch(name.to_string()),
        _ => PhaseEvent::ToolCall(name.to_string()),
    }
}

impl Default for ClaudeCliDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AgentDispatcher for ClaudeCliDispatcher {
    fn cli_run_for(&self, _agent: &str) -> Option<crate::bot::dispatcher::CliRun> {
        let vendor = crate::bot::vendor::Vendor::of(crate::config::DispatcherKind::Claude)?;
        // A process per turn: it is on whatever is installed.
        Some(crate::bot::dispatcher::CliRun { vendor, program: self.binary.clone(), runs_installed: Some(true) })
    }

    fn quota_vendor_for(&self, _agent: &str) -> Option<crate::bot::vendor::Vendor> {
        Some(crate::bot::vendor::Vendor::Claude)
    }

    fn model_label(&self) -> String {
        self.model.as_deref().unwrap_or("claude").to_string()
    }

    /// claude persists each session's transcript on its own side
    /// (`~/.claude/`), and kage persists the per-agent `session_id` under
    /// [`Self::sessions_persist_dir`]; together the `--resume <id>` pair
    /// survives a kage restart, so a `persistent_session` agent is
    /// [`SessionState::PersistedToDisk`]. Ephemeral agents get
    /// [`SessionState::Stateless`] because each turn passes
    /// `--no-session-persistence` and never persists an id.
    fn session_state_for(&self, agent: &LoadedAgent) -> crate::bot::dispatcher::SessionState {
        use crate::bot::dispatcher::SessionState;
        if agent.persistent_session {
            SessionState::PersistedToDisk
        } else {
            SessionState::Stateless
        }
    }

    fn effort_token(&self, level: EffortLevel) -> Option<&'static str> {
        Some(effort_to_claude(level))
    }

    fn effort_name(&self, effort: EffortLevel) -> String {
        effort_to_claude(effort).to_string()
    }

    async fn dispatch(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
    ) -> Result<AgentResponse, DispatchError> {
        // Pipeline always calls dispatch_with_effort; delegate so the
        // required trait method stays valid (uses the default L3 tier).
        self.dispatch_with_effort(agent, source_role, text, EffortLevel::default())
            .await
    }

    /// Native streaming — real deltas, not the trait's fake single chunk.
    ///
    /// `--output-format stream-json` needs `--verbose` and
    /// `--include-partial-messages` alongside it; without the last one the
    /// stream carries no partial text and this would be the old behaviour with
    /// extra parsing.
    ///
    /// The completion future owns the child so the caller cannot drop the
    /// process while deltas are still arriving. Session id and actual model
    /// come from the final `result` line, matching what the non-streaming path
    /// pulls out of the JSON envelope — the reply tag must not change depending
    /// on which path answered.
    async fn dispatch_streaming(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
    ) -> Result<StreamingHandle, DispatchError> {
        let system_prompt = self.build_system_prompt(agent, source_role);
        let persisted_id = self.read_persisted_session(&agent.handle.name);
        let session =
            decide_session_args(agent.persistent_session, persisted_id.is_some(), false);

        let mut cmd = self.base_command(agent, &system_prompt, "stream-json");
        cmd.arg("--verbose").arg("--include-partial-messages");
        match session {
            SessionArgs::Resume => {
                if let Some(id) = &persisted_id {
                    cmd.arg("--resume").arg(id);
                }
            }
            SessionArgs::NoPersistence => {
                cmd.arg("--no-session-persistence");
            }
            SessionArgs::FreshPersistent => {}
        }
        if let Some(m) = &self.model {
            cmd.arg("--model").arg(m);
        }
        cmd.arg("--effort").arg(effort_to_claude(effort));

        let turn_input = format!(
            "{}\n{}{}",
            crate::bot::startup_context::build_requester_line(&self.roles, source_role),
            self.usage_board.input_lines(Vendor::Claude, chrono::Utc::now()),
            text
        );

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::bot::turn_control::check(&agent.handle.name)?;
        let mut child = cmd.spawn().map_err(|e| DispatchError::Backend {
            agent: agent.handle.name.clone(),
            message: format!("failed to spawn claude: {e}"),
        })?;

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(turn_input.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
        let pid = child.id();
        let pipes = crate::bot::proc_tree::child_pipes(&child);
        let budget = crate::bot::turn_control::Budget::new(crate::bot::turn_control::limit_or(self.call_timeout));
        let stdout = child.stdout.take().ok_or_else(|| DispatchError::Backend {
            agent: agent.handle.name.clone(),
            message: "claude produced no stdout pipe".into(),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| DispatchError::Backend {
            agent: agent.handle.name.clone(),
            message: "claude produced no stderr pipe".into(),
        })?;

        let (tx, rx) = tokio::sync::mpsc::channel(64);
        // Same vendor-neutral phase channel Codex uses. Claude's stream-json
        // exposes reasoning/text/tool lifecycle events even though it has no
        // explicit "commentary" role, so the shared observer can keep the
        // scratchpad useful without depending on model-authored prose.
        let (phase_tx, phase_rx) = tokio::sync::mpsc::channel(32);
        let agent_name = agent.handle.name.clone();
        let (usage_board, model) = (self.usage_board, self.model.clone());
        let sessions_dir = self.sessions_persist_dir.clone();
        let persist_session = matches!(session, SessionArgs::Resume | SessionArgs::FreshPersistent);
        // PR-G: captured here — the task-local tracking number does not
        // cross the spawn below.
        let usage_started = std::time::Instant::now();
        let usage_trace = crate::usage::current_trace();
        let partial = crate::bot::partial_output::PartialLog::open(&agent.handle.name);

        let completion = tokio::spawn(async move {
            let stop_tx = tx.clone();
            let stop_agent = agent_name.clone();
            let mut stderr_task = tokio::spawn(drain_claude_stderr(stderr));
            let process = async {

            let mut reader = BufReader::new(stdout).lines();
            let mut final_text = String::new();
            let mut saw_result = false;
            let mut last_retry: Option<(String, u32, Option<u64>)> = None;
            // A category no retry can fix (`category_is_fatal`): the child is
            // killed on sight and the turn ends with an actionable message.
            let mut fatal_upstream: Option<(String, Option<u64>)> = None;
            let mut actual_model = None;
            let mut session_id = None;
            let mut unreported_subagents = 0u32;
            let mut meter = crate::usage::ClaudeTurn::default();
            let mut pending_usage: Option<(Option<String>, crate::usage::Tokens, Option<f64>)> = None;
            let mut streamed = String::new();
            let mut seam = crate::bot::claude_stream::SeamJoiner::default();
            let mut diagnostic_stdout = String::new();
            let mut stale_resume = false;
            let mut terminal_error = crate::bot::claude_stream::TerminalApiError::default();
            let mut usage_limit = crate::bot::claude_stream::UsageLimitWatch::default();

            // Subagents still running keep a silent stream from looking idle.
            let mut subagents = crate::bot::claude_stream::SubagentTracker::default();
            while let Ok(Some(line)) = reader.next_line().await {
                // Structured retry/keepalive events do not count as progress.
                if crate::bot::claude_stream::is_activity(&line) { budget.activity(); }
                if let Some(running) = subagents.observe_change(&line) {
                    budget.background(running);
                }
                if diagnostic_stdout.len() < 64 * 1024 {
                    diagnostic_stdout
                        .extend(line.chars().take(64 * 1024 - diagnostic_stdout.len()));
                    diagnostic_stdout.push('\n');
                }
                let event = crate::bot::claude_stream::parse_event(&line);
                if let Some(event) = event.as_ref() {
                    terminal_error.observe(event);
                    usage_limit.observe(event);
                    note_usage_limit(usage_board, model.as_deref(), event);
                }
                match event {
                    Some(crate::bot::claude_stream::ClaudeEvent::ApiError { category, status }) => {
                        warn!(
                            target: "kage::dispatch",
                            agent = %agent_name,
                            vendor = "claude",
                            category = %category,
                            status = ?status,
                            "claude ended the attempt on an API error"
                        );
                    }
                    Some(crate::bot::claude_stream::ClaudeEvent::TextBreak) => {
                        seam.on_break();
                    }
                    Some(crate::bot::claude_stream::ClaudeEvent::ToolUse(name)) => {
                        seam.on_break();
                        if let Some(p) = &partial {
                            p.append(&format!("\n[工具 {name}]\n"));
                        }
                        if let Ok(event) = serde_json::from_str::<serde_json::Value>(&line)
                            && let Some(action) = super::vendor::Vendor::action_started(
                                crate::config::DispatcherKind::Claude,
                                event.pointer("/event/content_block/id").and_then(|v| v.as_str()),
                            )
                        {
                            // Progress is best effort. Drop a busy indicator rather than
                            // block stdout and lose the final answer behind it.
                            let _ = phase_tx.try_send(action);
                        }
                        let _ = phase_tx.try_send(claude_tool_phase(&name));
                    }
                    Some(crate::bot::claude_stream::ClaudeEvent::Phase(phase)) => {
                        let _ = phase_tx.try_send(phase);
                    }
                    Some(crate::bot::claude_stream::ClaudeEvent::TextDelta(d)) => {
                        let d = seam.on_text(d);
                        if let Some(p) = &partial {
                            p.append(&d);
                        }
                        streamed.push_str(&d);
                        // A closed receiver means the pump gave up; keep
                        // draining so the child still reaches its final line
                        // and the session id is not lost.
                        let _ = tx.send(Ok(d)).await;
                    }
                    Some(crate::bot::claude_stream::ClaudeEvent::Init { session_id: sid }) => {
                        session_id = sid.or(session_id);
                    }
                    Some(crate::bot::claude_stream::ClaudeEvent::ApiRetry {
                        error,
                        attempt,
                        max_retries,
                        status,
                    }) => {
                        warn!(
                            target: "kage::dispatch",
                            agent = %agent_name,
                            vendor = "claude",
                            category = %error,
                            transient = crate::bot::claude_stream::category_is_transient(&error),
                            attempt,
                            max_retries,
                            status = ?status,
                            "claude is retrying upstream"
                        );
                        if crate::bot::claude_stream::category_is_fatal(&error) {
                            fatal_upstream = Some((error, status));
                            let _ = child.kill().await;
                            break;
                        } else if crate::bot::claude_stream::category_is_transient(&error) {
                            last_retry = Some((error, attempt, status));
                        }
                    }
                    Some(crate::bot::claude_stream::ClaudeEvent::Final {
                        text,
                        is_error: _,
                        api_error_status: _,
                        session_id: sid,
                        model,
                        cost_usd,
                        result_index,
                        incremental_models,
                        tokens,
                        unreported_subagents: unreported,
                    }) => {
                        saw_result = true;
                        // A later empty `result` (the task-notification turn)
                        // must not wipe the answer an earlier one carried.
                        let had_text = !text.trim().is_empty();
                        if had_text {
                            final_text = text;
                        }
                        unreported_subagents = unreported;
                        // PR-G: one usage line per turn, written after the
                        // read loop. Several `result` lines (background
                        // subagents) each carry the cumulative cost, so
                        // recording each one would count the turn twice.
                        meter.observe(result_index, incremental_models.as_ref());
                        if pending_usage.is_none() || had_text {
                            pending_usage = Some((model.clone(), tokens, cost_usd));
                        }
                        actual_model = model;
                        session_id = sid.or(session_id);
                        if let Some(c) = cost_usd {
                            info!(
                                target: "kage::dispatch",
                                agent = %agent_name,
                                session_cost_usd = c,
                                "claude session cost (client-side estimate)"
                            );
                        }
                    }
                    Some(crate::bot::claude_stream::ClaudeEvent::RateLimit {
                        status,
                        limit_type,
                        resets_at,
                        quota,
                    }) => {
                        // Cache for the reply tag. Free — the event already
                        // arrived; before this it was parsed and dropped.
                        if let Some(q) = quota {
                            crate::bot::quota::record(
                                crate::bot::quota::VENDOR_CLAUDE,
                                q,
                            );
                        }
                        // Emitted on healthy turns too (status "allowed"), so
                        // only say something when it is not.
                        if status != "allowed" {
                            warn!(
                                target: "kage::dispatch",
                                agent = %agent_name,
                                vendor = "claude",
                                status = %status,
                                limit_type = %limit_type,
                                resets_at = ?resets_at,
                                "claude quota is not in the clear"
                            );
                        }
                    }
                    None => {
                        if detect_stale_resume(&line) {
                            stale_resume = true;
                        }
                    }
                }
            }
            if let Some((model, tokens, cost_usd)) = pending_usage.take() {
                crate::usage::record(meter.finish(crate::usage::TurnUsage {
                    agent: agent_name.clone(),
                    vendor: "claude",
                    model,
                    tokens,
                    cost_usd,
                    secs: usage_started.elapsed().as_secs_f64(),
                    trace: usage_trace.clone(),
                    note: None,
                }, session == SessionArgs::Resume));
            }
            // `tx` is deliberately still open here. The pump turns a channel
            // that closed with no chunks into its own generic error, and that
            // error wins the race — which is how "stream produced no chunks"
            // reached the screen instead of "claude is overloaded". Send the
            // real reason down the channel first, then close it.
            // The turn ended on a category no retry can fix (login expired,
            // billing, …). Join the path the 401-retry case already takes, so
            // the decision is made on structure and ahead of the non-zero-exit
            // branch below, which can only grep the whole stdout for words.
            if fatal_upstream.is_none() {
                fatal_upstream = terminal_error.fatal();
            }
            if let Some((category, status)) = fatal_upstream.as_ref() {
                // Same reason the UpstreamBusy branch below sends first: the
                // pump's own zero-chunk error must not win the race.
                let _ = tx
                    .send(Err(DispatchError::Backend {
                        agent: agent_name.clone(),
                        message: describe_fatal_upstream(category, *status),
                    }))
                    .await;
            }
            let refused = usage_limit.refusal(false).map(|r| usage_refused(&agent_name, r));
            // Left to the completion below, which also knows the exit code: a
            // "rate_limit" retry around a rejected limit is the refusal itself,
            // and what is sent here wins — it would say to ask again.
            let maybe_refused = usage_limit.saw_rejection()
                && last_retry.as_ref().is_some_and(|(category, ..)| category == "rate_limit");
            if refused.is_none() && !maybe_refused && streamed.trim().is_empty() {
                if let Some((category, attempts, status)) = last_retry.clone() {
                    let _ = tx
                        .send(Err(DispatchError::UpstreamBusy {
                            agent: agent_name.clone(),
                            vendor: "claude".into(),
                            category,
                            attempts,
                            status,
                        }))
                        .await;
                }
            }
            drop(tx);

            let status_result = child.wait().await;
            let stderr_text = (&mut stderr_task).await.unwrap_or_default();
            let status = status_result.map_err(|error| DispatchError::Backend {
                agent: agent_name.clone(),
                message: format!("failed waiting for claude stream: {error}"),
            })?;
            if let Some((category, status_code)) = fatal_upstream {
                // Must precede the generic non-zero-exit path: the kill's own
                // exit code would otherwise be reported as "claude exited
                // with -1", which is true and useless.
                return Err(DispatchError::Backend {
                    agent: agent_name.clone(),
                    message: describe_fatal_upstream(&category, status_code),
                });
            }
            if stale_resume {
                // Self-heal: drop the zombie id NOW so the retry layer's
                // second attempt (and any later turn) starts fresh instead of
                // resuming a conversation that no longer exists.
                if let Some(dir) = sessions_dir.as_ref() {
                    let _ = std::fs::remove_file(dir.join(format!("{agent_name}.txt")));
                }
                warn!(
                    target: "kage::dispatch",
                    agent = %agent_name,
                    "claude --resume pointed at a conversation that no longer exists; \
                     cleared the stale session id, a fresh-session retry follows"
                );
                return Err(DispatchError::Backend {
                    agent: agent_name.clone(),
                    message: format!(
                        "{STALE_RESUME_MSG_PREFIX} resumed conversation no longer exists; \
                         session id cleared"
                    ),
                });
            }
            // Whatever the exit code: a refusal is not an answer, and its
            // sentence must not be delivered as one.
            let refused = refused.or_else(|| {
                let refusal = usage_limit.refusal(!status.success())?;
                Some(usage_refused(&agent_name, refusal))
            });
            if let Some(error) = refused {
                return Err(error);
            }
            if !status.success() {
                let code = status.code();
                return Err(DispatchError::Backend {
                    agent: agent_name.clone(),
                    message: describe_cli_failure(code, &diagnostic_stdout, &stderr_text),
                });
            }
            if !saw_result && !streamed.trim().is_empty() {
                warn!(target: "kage::dispatch", agent = %agent_name, "claude_missing_result: successful exit without result, streamed reply may be incomplete");
            }
            // Prefer the final `result` line; fall back to what was streamed so
            // a truncated stream still delivers what the user already saw.
            let body = if final_text.trim().is_empty() {
                streamed
            } else {
                final_text
            };

            if body.trim().is_empty() {
                if let Some((category, attempts, status)) = last_retry {
                    return Err(DispatchError::UpstreamBusy {
                        agent: agent_name.clone(),
                        vendor: "claude".into(),
                        category,
                        attempts,
                        status,
                    });
                }
                return Err(DispatchError::Backend {
                    agent: agent_name.clone(),
                    message: "claude streamed no text".into(),
                });
            }

            if persist_session {
                if let (Some(dir), Some(sid)) = (sessions_dir.as_ref(), session_id.as_ref()) {
                    let path = dir.join(format!("{agent_name}.txt"));
                    let _ = std::fs::write(path, sid);
                }
            }

            if let Some(p) = &partial {
                p.finish_ok();
            }
            let body = subagent_wait_tail(&agent_name, unreported_subagents, body);
            Ok(AgentResponse {
                text: body,
                actual_model,
            })
            };
            tokio::select! {
                result = process => result,
                _ = crate::bot::proc_tree::watch_process(pid, pipes, &budget) => {
                    let _ = child.wait().await;
                    stderr_task.abort();
                    let error = || if budget.control.as_ref().is_some_and(|c| c.cancelled()) {
                        DispatchError::Cancelled(stop_agent.clone())
                    } else { DispatchError::Timeout(stop_agent.clone()) };
                    let _ = stop_tx.send(Err(error())).await;
                    Err(error())
                }
            }
        });

        Ok(StreamingHandle {
            chunks: rx,
            commentary: None,
            phases: Some(phase_rx),
            reasoning: None,
            completion,
        })
    }

    async fn dispatch_with_effort(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
    ) -> Result<AgentResponse, DispatchError> {
        // Normal turn: honour the agent's persistent/ephemeral session mode.
        self.dispatch_retrying_transient(agent, source_role, text, effort, false)
            .await
    }

    /// Cron single-shot: force a fully stateless turn (never `--resume`,
    /// always `--no-session-persistence`, never persist a session id) so
    /// background jobs cannot resume or pollute the agent's live
    /// conversation session — even for a `persistent_session` agent.
    async fn dispatch_ephemeral(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
    ) -> Result<AgentResponse, DispatchError> {
        self.dispatch_retrying_transient(agent, source_role, text, effort, true)
            .await
    }

    /// Reset `agent`'s session so the next turn starts a fresh claude
    /// session: delete the persisted `session_id` file, so
    /// `decide_session_args` sees no id and returns `FreshPersistent`. The
    /// reactive fallback for when compaction itself overflowed. No-op when
    /// no persist dir is configured.
    async fn reset_session(&self, agent: &LoadedAgent) -> Result<(), DispatchError> {
        self.remove_persisted_session(&agent.handle.name);
        info!(
            target: "kage::dispatch",
            agent = %agent.handle.name,
            "session reset — next turn starts a fresh claude session"
        );
        Ok(())
    }
}

/// PR-G: write the usage line for a `--output-format json` turn. Anything
/// that is not a result envelope with usage or cost writes nothing.
fn record_json_usage(agent: &str, stdout: &str, started: std::time::Instant,
    meter: crate::usage::ClaudeTurn, resumed: bool) {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(stdout.trim()) else {
        return;
    };
    let tokens = parsed
        .get("usage")
        .map(crate::usage::from_claude_usage)
        .unwrap_or_default();
    let cost_usd = parsed.get("total_cost_usd").and_then(|v| v.as_f64());
    if tokens.is_empty() && cost_usd.is_none() && !meter.has_details() {
        return;
    }
    crate::usage::record(meter.finish(crate::usage::TurnUsage {
        agent: agent.to_string(),
        vendor: "claude",
        model: parsed
            .get("modelUsage")
            .and_then(crate::bot::claude_stream::pick_answering_model),
        tokens,
        cost_usd,
        secs: started.elapsed().as_secs_f64(),
        trace: crate::usage::current_trace(),
        note: None,
    }, resumed));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PR-G 呼叫點：兩條 claude 路徑（--output-format json 與 stream-json）
    /// 都要寫用量。只測 usage.rs 的話，任一路徑漏接都是綠的。
    #[test]
    fn json_usage_ignores_non_envelopes() {
        // No sink installed in unit tests → record is a no-op; this only
        // proves the parser does not panic on junk or error text.
        record_json_usage("x", "not json", std::time::Instant::now(), Default::default(), false);
        record_json_usage("x", "{}", std::time::Instant::now(), Default::default(), false);
    }

    /// R2 呼叫點：json 路徑改跑 stream-json 才能邊收邊落檔；收完要先把
    /// stdout 換回 result 那一行（＝原本的 json 信封），用量、限流、session
    /// id 才讀得到。成功才標 ok。
    #[test]
    fn json_path_streams_into_the_partial_log_and_reads_one_envelope() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let code: String = src
            .split(&["#[cfg(", "test)]"].concat())
            .next()
            .unwrap()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let start = code.find("async fn dispatch_inner(").unwrap();
        let body = code[start..].split("\n    async fn ").next().unwrap();
        let fmt = body.find(&["base_command(agent, &system_prompt, ", "\"stream-json\")"].concat()).expect("json 路徑要跑 stream-json");
        let tee = body.find(&["partial.clone().map(crate::bot::partial_output::", "claude_stream_json_tee)"].concat()).expect("tee 要傳進等待");
        let env = body.find(&["output.stdout = crate::bot::partial_output::", "claude_envelope_from_stream_metered(&output.stdout, &mut meter)"].concat()).expect("要換回信封");
        let usage = body.find("record_json_usage(").unwrap();
        assert!(fmt < tee && tee < env && env < usage, "信封要在讀用量之前換好");
        let ok = body.rfind(&["p.finish", "_ok()"].concat()).expect("成功要標 ok");
        let last_ok = body.rfind("Ok(AgentResponse").unwrap();
        assert!(ok < last_ok, "finish_ok 要在成功回傳前");
        assert!(body.contains(&["cmd.arg(\"--", "verbose\")"].concat()), "stream-json 要 --verbose");
    }

    #[test]
    fn both_claude_paths_record_usage() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let code: String = src
            .split(&["#[cfg(", "test)]"].concat())
            .next()
            .unwrap()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let body_of = |f: &str| {
            let start = code.find(f).unwrap_or_else(|| panic!("{f} 不見了"));
            code[start..].split("\n    async fn ").next().unwrap().to_string()
        };
        let stream = body_of("async fn dispatch_streaming(");
        assert!(stream.contains(&["crate::usage::", "record("].concat()), "串流路徑沒有寫用量");
        // json 路徑：失敗回合也要記 → 呼叫要在檢查離開碼之前。
        let inner = body_of("async fn dispatch_inner(");
        let rec = inner.find(&["record_json_", "usage("].concat()).expect("json 路徑沒有寫用量");
        let exit_check = inner.find(&["if !output.status.", "success()"].concat()).expect("離開碼檢查不見了");
        assert!(rec < exit_check, "json 路徑要在檢查離開碼之前記用量，否則失敗回合漏記");
    }
    use crate::agents::AgentHandle;
    use crate::config::BoundarySpec;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn system_prompt_includes_layers_role_context_and_map() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("TLDR.md"), "tldr line").unwrap();
        fs::write(dir.path().join("SUMMARY.md"), "summary line").unwrap();
        fs::write(dir.path().join("CONTEXT.md"), "context line").unwrap();
        let agent = LoadedAgent {
            handle: AgentHandle {
                name: "assistant".into(),
                repo_path: dir.path().to_path_buf(),
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        };
        let d = ClaudeCliDispatcher::new();
        let s = d.build_system_prompt(&agent, "owner");
        assert!(s.contains("agent \"assistant\""));
        assert!(s.contains("role \"owner\""));
        assert!(s.contains("tldr line"));
        assert!(s.contains("summary line"));
        // Now drawn from the shared vendor-neutral grounding: CONTEXT + map.
        assert!(s.contains("context line"), "CONTEXT layer now included");
        assert!(s.contains("== MEMORY MAP =="), "navigation map now included");
        // Cross-agent relay ([KAGE_ASK]) must be taught to claude-backed agents
        // too — before this the claude system prompt carried no capability
        // prose at all, so the relay was never taught here.
        assert!(s.contains("KAGE_ASK"), "claude prompt teaches the cross-agent marker");
    }

    fn agent_named(name: &str, repo: &std::path::Path) -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle { name: name.into(), repo_path: repo.to_path_buf() },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    #[test]
    fn system_prompt_points_other_agents_at_the_configured_main_agent() {
        let dir = tempfile::tempdir().unwrap();
        let d = ClaudeCliDispatcher::new().with_main_agent("Hub");
        let s = d.build_system_prompt(&agent_named("Kitchen", dir.path()), "owner");
        assert!(s.contains("[KAGE_ASK: agent=Hub, q="), "{s}");
        assert!(s.contains("kokoro（Hub 的記憶倉）"), "{s}");
    }

    #[test]
    fn system_prompt_tells_the_main_agent_it_is_the_one_asked() {
        let dir = tempfile::tempdir().unwrap();
        let d = ClaudeCliDispatcher::new().with_main_agent("Hub");
        let s = d.build_system_prompt(&agent_named("Hub", dir.path()), "owner");
        assert!(!s.contains("agent=Hub, q="), "the main agent must not be told to ask itself:\n{s}");
        assert!(!s.contains("kokoro（"), "its own memory repo is not forbidden:\n{s}");
        assert!(s.contains("主 agent"), "{s}");
    }

    #[test]
    fn session_args_ephemeral_always_stateless() {
        // Cron ephemeral turn: no matter the persistent / persisted-id
        // state, force NoPersistence (never --resume, never persist).
        for persistent in [false, true] {
            for has_id in [false, true] {
                assert_eq!(
                    decide_session_args(persistent, has_id, true),
                    SessionArgs::NoPersistence,
                    "ephemeral must be stateless (persistent={persistent}, has_id={has_id})"
                );
            }
        }
    }

    #[test]
    fn session_args_full_matrix() {
        // Non-persistent agent: always NoPersistence regardless of id state.
        assert_eq!(
            decide_session_args(false, false, false),
            SessionArgs::NoPersistence
        );
        assert_eq!(
            decide_session_args(false, true, false),
            SessionArgs::NoPersistence
        );
        // Persistent agent, no persisted id yet (first turn): FreshPersistent.
        assert_eq!(
            decide_session_args(true, false, false),
            SessionArgs::FreshPersistent
        );
        // Persistent agent, persisted id on disk: resume by explicit id.
        assert_eq!(
            decide_session_args(true, true, false),
            SessionArgs::Resume
        );
    }

    #[test]
    fn defaults_are_sensible() {
        let d = ClaudeCliDispatcher::new();
        assert_eq!(d.binary, PathBuf::from("claude"));
        assert!(d.model.is_none());
        assert_eq!(d.call_timeout, Vendor::turn_limit(DispatcherKind::Claude));
        assert!(d.settings.is_none(), "no settings overlay by default");
        assert!(
            d.sessions_persist_dir.is_none(),
            "no sessions persist dir by default"
        );
    }

    #[test]
    fn builders_chain() {
        let tmp = TempDir::new().unwrap();
        let d = ClaudeCliDispatcher::new()
            .with_binary("/usr/local/bin/claude")
            .with_model("opus")
            .with_timeout(Duration::from_secs(30))
            .with_settings("/data/claude-settings.json")
            .with_sessions_persist_dir(tmp.path().to_path_buf());
        assert_eq!(d.binary, PathBuf::from("/usr/local/bin/claude"));
        assert_eq!(d.model.as_deref(), Some("opus"));
        assert_eq!(d.call_timeout, Duration::from_secs(30));
        assert_eq!(d.settings.as_deref(), Some("/data/claude-settings.json"));
        assert_eq!(d.sessions_persist_dir.as_deref(), Some(tmp.path()));
    }

    #[test]
    fn effort_maps_to_claude_tiers() {
        assert_eq!(effort_to_claude(EffortLevel::L1), "low");
        assert_eq!(effort_to_claude(EffortLevel::L2), "medium");
        assert_eq!(effort_to_claude(EffortLevel::L3), "high");
        assert_eq!(effort_to_claude(EffortLevel::L4), "xhigh");
        assert_eq!(effort_to_claude(EffortLevel::L5), "max");
    }

    #[test]
    fn effort_token_and_name_reflect_tier() {
        let d = ClaudeCliDispatcher::new();
        assert_eq!(d.effort_token(EffortLevel::L5), Some("max"));
        assert_eq!(d.effort_token(EffortLevel::L1), Some("low"));
        assert_eq!(d.effort_name(EffortLevel::L3), "high");
    }

    #[test]
    fn parse_session_id_handles_all_shapes() {
        // Field present (real claude envelope shape).
        assert_eq!(
            parse_session_id(r#"{"result":"hi","session_id":"abc-123"}"#),
            Some("abc-123".to_string())
        );
        // Field absent.
        assert_eq!(parse_session_id(r#"{"result":"hi"}"#), None);
        // Not JSON at all (pre-R22 plain-text fallback path).
        assert_eq!(parse_session_id("just some text"), None);
        // Present but empty / whitespace → treated as absent.
        assert_eq!(parse_session_id(r#"{"session_id":"   "}"#), None);
        // Present but wrong type → absent.
        assert_eq!(parse_session_id(r#"{"session_id":123}"#), None);
    }

    #[test]
    fn session_persist_write_read_overwrite_delete() {
        let dir = TempDir::new().unwrap();
        let d = ClaudeCliDispatcher::new().with_sessions_persist_dir(dir.path().to_path_buf());
        // Missing file → None.
        assert_eq!(d.read_persisted_session("旅遊"), None);
        // Write then read.
        d.write_persisted_session("旅遊", "sess-1");
        assert_eq!(d.read_persisted_session("旅遊"), Some("sess-1".to_string()));
        // Overwrite with the latest id (the per-turn behaviour).
        d.write_persisted_session("旅遊", "sess-2");
        assert_eq!(d.read_persisted_session("旅遊"), Some("sess-2".to_string()));
        // Delete → back to None.
        d.remove_persisted_session("旅遊");
        assert_eq!(d.read_persisted_session("旅遊"), None);
    }

    #[test]
    fn distinct_agents_get_distinct_session_files() {
        // The core of the fix: agents keyed by NAME get separate files, so
        // 財務 and 旅遊 can never resume each other's session (the CWD
        // collision that leaked conversation across agents).
        let dir = TempDir::new().unwrap();
        let d = ClaudeCliDispatcher::new().with_sessions_persist_dir(dir.path().to_path_buf());
        d.write_persisted_session("財務", "fin-sess");
        d.write_persisted_session("旅遊", "travel-sess");
        assert_eq!(d.read_persisted_session("財務"), Some("fin-sess".to_string()));
        assert_eq!(
            d.read_persisted_session("旅遊"),
            Some("travel-sess".to_string())
        );
        assert_ne!(d.session_file_path("財務"), d.session_file_path("旅遊"));
    }

    #[test]
    fn no_persist_dir_is_a_safe_noop() {
        // Without a persist dir, reads return None and writes/removes are
        // silent no-ops (no panic), so persistent turns just start fresh.
        let d = ClaudeCliDispatcher::new();
        assert!(d.session_file_path("財務").is_none());
        assert_eq!(d.read_persisted_session("財務"), None);
        d.write_persisted_session("財務", "x");
        d.remove_persisted_session("財務");
        assert_eq!(d.read_persisted_session("財務"), None);
    }

    #[tokio::test]
    async fn reset_session_deletes_persisted_file() {
        let dir = TempDir::new().unwrap();
        let d = ClaudeCliDispatcher::new().with_sessions_persist_dir(dir.path().to_path_buf());
        d.write_persisted_session("財務", "sess-xyz");
        let path = d.session_file_path("財務").unwrap();
        assert!(path.exists());
        let agent = LoadedAgent {
            handle: AgentHandle {
                name: "財務".into(),
                repo_path: dir.path().to_path_buf(),
            },
            boundary: BoundarySpec::default(),
            persistent_session: true,
            routing: Default::default(),
            thread_id: 0,
        };
        d.reset_session(&agent).await.unwrap();
        assert!(!path.exists(), "reset_session must delete the persisted id");
    }

    #[test]
    fn cli_failure_falls_back_to_stdout_when_stderr_empty() {
        let msg = describe_cli_failure(
            Some(1),
            "There's an issue with the selected model (bogus). It may not exist",
            "",
        );
        assert!(msg.contains("bogus"), "stdout must be surfaced: {msg}");
    }

    #[test]
    fn cli_failure_prefers_stderr_when_present() {
        let msg = describe_cli_failure(Some(2), "on stdout", "on stderr");
        assert!(msg.contains("on stderr"), "{msg}");
        assert!(!msg.contains("on stdout"), "{msg}");
    }

    #[test]
    fn cli_failure_auth_expiry_gives_actionable_login_hint() {
        for text in [
            "Please run /login to authenticate",
            "Invalid API key",
            "OAuth token expired",
            "Failed to authenticate: OAuth session expired and could not be refreshed",
        ] {
            let msg = describe_cli_failure(Some(1), text, "");
            assert!(msg.contains("登入"), "auth hint missing for {text:?}: {msg}");
            assert!(
                msg.contains("/modelauth"),
                "must name the TG fix for {text:?}: {msg}"
            );
        }
    }

    #[test]
    fn transient_server_errors_are_recognised() {
        assert!(looks_like_transient_server_error(
            "API Error: 529 Overloaded. This is a server-side issue, usually temporary"
        ));
        assert!(looks_like_transient_server_error("503 Service Unavailable"));
        assert!(looks_like_transient_server_error("502 Bad Gateway"));
    }

    #[test]
    fn permanent_errors_are_not_treated_as_transient() {
        // Retrying these just doubles the wait before the same failure.
        assert!(!looks_like_transient_server_error(
            "Invalid API key · Please run /login"
        ));
        assert!(!looks_like_transient_server_error(
            "You've hit your monthly spend limit"
        ));
        assert!(!looks_like_transient_server_error("model not found"));
    }

    #[test]
    fn transient_failure_message_says_it_is_not_the_users_fault() {
        let msg = describe_cli_failure(Some(1), "API Error: 529 Overloaded", "");
        assert!(msg.contains("529"), "must name the status: {msg}");
        assert!(
            msg.contains("不是你的問題"),
            "a server-side fault must not read like the user broke something: {msg}"
        );
        assert!(!msg.contains("/login"), "must not be confused with the auth hint");
    }

    #[test]
    fn cli_failure_does_not_cry_auth_on_unrelated_errors() {
        let msg = describe_cli_failure(Some(1), "rate limit exceeded, try again later", "");
        assert!(!msg.contains("登入"), "false positive auth hint: {msg}");
        assert!(msg.contains("rate limit"), "{msg}");
    }

    #[test]
    #[test]
    fn stale_resume_signature_is_detected() {
        assert!(detect_stale_resume(
            "No conversation found with session ID: 00000000-0000-4000-8000-000000000009"
        ));
        assert!(detect_stale_resume("no conversation found with session id: x"));
        assert!(!detect_stale_resume("claude streamed no text"));
        assert!(!detect_stale_resume("529 overloaded"));
    }

    /// The CLI's stale-resume notice with a session id, assembled from words.
    fn stale_notice() -> String {
        ["No", "conversation", "found", "with", "session", "ID:", "0000abcd"].join(" ")
    }

    #[test]
    fn a_stale_notice_quoted_inside_a_json_line_is_not_the_cli_speaking() {
        let notice = stale_notice();
        let tool_result = serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": [{
                "type": "tool_result",
                "tool_use_id": "toolu_1",
                "content": format!("121 // {notice}"),
            }]},
        })
        .to_string();
        let assistant = serde_json::json!({
            "type": "assistant",
            "message": {"content": [{"type": "text", "text": format!("log 裡那行是「{notice}」")}]},
        })
        .to_string();
        let envelope =
            serde_json::json!({"type": "result", "result": notice, "session_id": "s-1"}).to_string();
        let array = serde_json::json!([notice]).to_string();
        for line in [&tool_result, &assistant, &envelope, &array] {
            assert!(line.contains(&notice), "fixture must really carry the notice: {line}");
            assert!(
                !detect_stale_resume(line),
                "a quoted notice was read as the CLI's own: {line}"
            );
        }
        // The non-streaming seams hand over the whole stdout in one piece.
        let healthy_stdout = format!(
            "{}\n{tool_result}\n{envelope}\n",
            r#"{"type":"system","subtype":"init","session_id":"s-1"}"#
        );
        assert!(!detect_stale_resume(&healthy_stdout));
    }

    /// The other direction: the real notice is one bare line, and it has to be
    /// found even when the lines around it are JSON events.
    #[test]
    fn a_bare_stale_notice_is_still_caught_among_json_lines() {
        let notice = stale_notice();
        let stdout = format!(
            "{}\n{notice}\n",
            r#"{"type":"system","subtype":"init","session_id":"s-1"}"#
        );
        assert!(detect_stale_resume(&stdout));
        // A logging prefix does not make the line JSON.
        assert!(detect_stale_resume(&format!("  [error] {notice}")));
    }

    #[test]
    fn stale_resume_detection_is_wired_at_every_seam() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let pump = format!("if detect_stale_resume({})", "&line");
        let flag = format!("if {} {{", "stale_resume");
        let exit0 = format!("if detect_stale_resume({})", "&raw");
        let retry = format!("message.starts_with({})", "STALE_RESUME_MSG_PREFIX");
        let transient = format!("if looks_like_transient_server_error({})", "&message");
        // 1. The streaming pump watches unparseable lines.
        assert!(src.contains(&pump), "pump's None arm must inspect plain lines");
        // 2. The streaming completion branches on the stale flag (and clears
        //    the zombie file inside that branch).
        assert!(src.contains(&flag), "completion must branch on the stale flag");
        // 3. The exit-0 non-streaming path checks before envelope parsing.
        assert!(src.contains(&exit0), "exit-0 path must catch the stale line");
        // 4. The retry layer recognises the marker and reruns the turn —
        //    BEFORE the generic transient arm, so it retries without sleeping.
        let stale_at = src.find(&retry).expect("retry layer must handle the stale marker");
        let transient_at = src.find(&transient).expect("transient arm exists");
        assert!(stale_at < transient_at, "stale arm must precede the transient arm");
    }

    fn cli_failure_with_both_streams_empty_says_so() {
        let msg = describe_cli_failure(Some(1), "  ", "");
        assert!(msg.contains("空的"), "{msg}");
        assert!(!msg.trim().ends_with(':'), "no dangling colon: {msg}");
    }


    const REAL_429: &str = r#"{"is_error":true,"num_turns":10,
        "total_cost_usd":14.1648,"terminal_reason":"api_error",
        "api_error_status":429,
        "result":"You've hit your session limit · resets 8am (Asia/Taipei)",
        "type":"result"}"#;

    #[test]
    fn detects_the_real_session_limit_payload() {
        let raw = detect_rate_limit(REAL_429).expect("429 payload must be recognised");
        assert!(
            raw.contains("session limit") && raw.contains("8am"),
            "the vendor's own words go to the user so he knows when it returns: {raw}"
        );
    }

    #[test]
    fn a_different_status_is_not_a_rate_limit() {
        let five_two_nine = r#"{"api_error_status":529,"result":"Overloaded"}"#;
        assert!(
            detect_rate_limit(five_two_nine).is_none(),
            "529 is transient overload with its own retry path — treating it as \
             a quota limit would pause the agent instead of retrying"
        );
    }

    #[test]
    fn non_json_output_is_not_a_rate_limit() {
        // A crash, an auth failure, or a truncated stream must never be
        // reported as "out of quota" — that would silently stop the agent.
        assert!(detect_rate_limit("claude: command not found").is_none());
        assert!(detect_rate_limit("").is_none());
        assert!(detect_rate_limit(r#"{"result":"fine"}"#).is_none());
    }

    #[test]
    fn a_429_without_prose_still_classifies() {
        let bare = r#"{"api_error_status":429}"#;
        assert!(
            detect_rate_limit(bare).is_some(),
            "the status is the signal; missing prose must not un-classify it"
        );
    }

    /// Guard for the **call site**. The detector returning the right answer is
    /// worthless if the dispatcher still builds a generic `Backend` error —
    /// which is precisely what happened for the two weeks this was designed
    /// but not wired.
    #[test]
    fn the_dispatcher_classifies_before_falling_back_to_backend() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];

        let detect = body
            .find("if let Some(raw) = detect_rate_limit(&stdout)")
            .expect("the failure path must classify a usage limit");
        let generic = body
            .find("message: describe_cli_failure(output.status.code()")
            .expect("the generic fallback should still exist");
        assert!(
            detect < generic,
            "the rate-limit check must run BEFORE the generic Backend error, \
             otherwise every 429 is reported as an opaque CLI failure"
        );
    }


    #[test]
    fn the_default_permission_mode_is_auto_not_a_bypass() {
        let d = ClaudeCliDispatcher::new();
        assert_eq!(d.permission_mode, DEFAULT_PERMISSION_MODE);
        assert_eq!(d.permission_mode, "auto");
        assert_ne!(
            d.permission_mode, BYPASS_PERMISSION_MODE,
            "預設不該是關掉所有檢查的那個"
        );
    }

    #[test]
    fn a_blank_override_does_not_produce_an_empty_flag() {
        // 空字串通常是 .env 裡寫了 `CLAUDE_PERMISSION_MODE=` 忘了填。
        // 照單全收會 spawn `claude --permission-mode ""`，claude 直接拒絕，
        // 而症狀會是「所有 agent 突然全掛」——很難連回這一行。
        for blank in ["", "   ", "\t"] {
            let d = ClaudeCliDispatcher::new().with_permission_mode(blank);
            assert_eq!(d.permission_mode, "auto", "空白覆寫要退回預設");
        }
        let d = ClaudeCliDispatcher::new().with_permission_mode(BYPASS_PERMISSION_MODE);
        assert_eq!(d.permission_mode, "bypassPermissions", "有值就要生效");
    }

    /// 呼叫端守衛：spawn 的時候要真的把它傳給 claude。
    ///
    /// 欄位設對了、旗標沒接上，所有欄位測試都會是綠的，而實際跑的還是舊行為。
    #[test]
    fn the_spawn_actually_passes_the_permission_mode() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            body.contains(r#".arg("--permission-mode")"#)
                && body.contains(".arg(&self.permission_mode)"),
            "spawn 必須帶上 --permission-mode <self.permission_mode>"
        );
        // 比對「有沒有把它當旗標傳出去」，不是「檔案裡有沒有這串字」——
        // 上面兩段說明歷史的註解就提到它，第一版因此永遠是紅的。
        assert!(
            !body.contains(r#".arg("--dangerously-skip-permissions")"#),
            "舊旗標會覆蓋 permission-mode，兩個不能同時傳給 claude"
        );
    }

    #[test]
    fn both_claude_construction_sites_honour_the_same_env_overrides() {
        let src = include_str!("../main.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        for var in [
            "CLAUDE_BIN",
            "CLAUDE_MODEL",
            "CLAUDE_TIMEOUT_SECS",
            "CLAUDE_SETTINGS",
            "CLAUDE_PERMISSION_MODE",
        ] {
            // /modelauth registers a third Claude process construction path.
            // It only shares the binary override; model/effort/settings are
            // dispatch concerns and must remain at the two dispatcher sites.
            let expected = if var == "CLAUDE_BIN" { 3 } else { 2 };
            assert_eq!(
                body.matches(&format!("std::env::var(\"{var}\")")).count(),
                expected,
                "{var} 必須在所有適用的 claude 建構點都讀取；少一邊就會出現\
                 「改了設定但某些 agent 沒吃到」這種只在特定路徑才發生的怪事"
            );
        }
    }

    #[test]
    fn fatal_upstream_messages_say_what_to_press() {
        let auth = describe_fatal_upstream("authentication_failed", Some(401));
        assert!(auth.contains("/modelauth"), "got: {auth}");
        assert_eq!(
            auth,
            describe_cli_failure(Some(1), "authentication failed", ""),
            "兩個出口的登入提示必須是同一句，不能各寫各的"
        );
        assert!(describe_fatal_upstream("billing_error", Some(402)).contains("billing_error"));
        assert!(describe_fatal_upstream("model_not_found", None).contains("/model"));
        assert!(describe_fatal_upstream("weird", Some(418)).contains("weird"));
    }

    /// Call-site guard (8/02 directive): the helper is worthless unless the
    /// streaming loop classifies the event, kills the child, and returns the
    /// fatal message BEFORE the generic exit-code path can swallow it.
    #[test]
    fn native_streaming_kills_the_child_on_a_fatal_category() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let start = body
            .find("async fn dispatch_streaming")
            .expect("native streaming implementation");
        let arm = &body[start..];
        let end = arm
            .find("\n    async fn dispatch_with_effort")
            .unwrap_or(arm.len());
        let arm = &arm[..end];

        let classify = arm
            .find("category_is_fatal(&error)")
            .expect("串流迴圈必須用 category_is_fatal 分類 api_retry 事件");
        let kill = arm
            .find("child.kill()")
            .expect("致命類別要立刻砍掉 claude 子程序，不陪它重試 10 次");
        assert!(kill > classify, "kill 必須在分類之後");
        let fatal_return = arm
            .rfind("describe_fatal_upstream(")
            .expect("致命錯誤要走 describe_fatal_upstream，不能退化成 generic exit 訊息");
        let generic = arm
            .find("describe_cli_failure(code")
            .expect("generic exit path still exists");
        assert!(
            fatal_return < generic,
            "致命訊息必須在 generic 退出碼訊息之前 return，否則 kill 的 -1 會蓋掉原因"
        );
    }

    /// The real thing, end to end: a fake `claude` that reports a 401 as an
    /// `api_retry` event and then sleeps through its "retry". The turn must
    /// end in seconds with the /modelauth hint — not in 20 seconds with
    /// "streamed no text". Mutation check: remove `child.kill()` and this
    /// takes the full sleep and fails on the clock.
    #[tokio::test]
    async fn a_401_api_retry_ends_the_turn_in_seconds_with_the_modelauth_hint() {
        use crate::bot::dispatcher::AgentDispatcher;
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let script = dir.path().join("claude");
        // `sleep` gets its own fds so the pipes close the moment the shell dies.
        fs::write(
            &script,
            "#!/bin/sh\ncat >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-1\"}'\n\
             echo '{\"type\":\"system\",\"subtype\":\"api_retry\",\"attempt\":1,\"max_retries\":10,\"retry_delay_ms\":30000,\"error_status\":401,\"error\":\"authentication_failed\"}'\n\
             sleep 20 >/dev/null 2>&1 </dev/null\n\
             echo '{\"type\":\"result\",\"result\":\"\",\"session_id\":\"s-1\"}'\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let agent = LoadedAgent {
            handle: AgentHandle {
                name: "probe".into(),
                repo_path: dir.path().to_path_buf(),
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        };
        let d = ClaudeCliDispatcher::new().with_binary(&script);

        let started = std::time::Instant::now();
        let handle = d
            .dispatch_streaming(&agent, "owner", "hi", EffortLevel::default())
            .await
            .expect("spawn");
        let outcome = handle.completion.await.expect("join");
        let elapsed = started.elapsed();

        let err = outcome.expect_err("a 401 must fail the turn, not return empty text");
        assert!(err.to_string().contains("/modelauth"), "got: {err}");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "took {elapsed:?} — the child was not killed, it slept through its retry"
        );
    }

    #[tokio::test]
    async fn text_after_a_tool_call_reaches_the_channel_as_a_new_paragraph() {
        use crate::bot::dispatcher::AgentDispatcher;
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let script = dir.path().join("claude");
        let stream = dir.path().join("stream.ndjson");
        let marker = crate::bot::tg_sender::SPLIT_MARKER;
        let lines = [
            r#"{"type":"system","subtype":"init","session_id":"s-1"}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"message_start"},"parent_tool_use_id":null}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"parent_tool_use_id":null}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"我先去查一下，馬上回你。"}},"parent_tool_use_id":null}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}},"parent_tool_use_id":null}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"message_stop"},"parent_tool_use_id":null}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"message_start"},"parent_tool_use_id":null}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"parent_tool_use_id":null}"#.to_string(),
            format!(
                r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{marker}\n\n結果是 hi"}}}},"parent_tool_use_id":null}}"#
            ),
            format!(r#"{{"type":"result","result":"{marker}\n\n結果是 hi","session_id":"s-1"}}"#),
        ];
        fs::write(&stream, lines.join("\n") + "\n").unwrap();
        fs::write(
            &script,
            format!("#!/bin/sh\ncat >/dev/null\ncat '{}'\n", stream.display()),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let agent = LoadedAgent {
            handle: AgentHandle {
                name: "probe".into(),
                repo_path: dir.path().to_path_buf(),
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        };
        let d = ClaudeCliDispatcher::new().with_binary(&script);
        let mut handle = d
            .dispatch_streaming(&agent, "owner", "hi", EffortLevel::default())
            .await
            .expect("spawn");
        let mut phase_rx = handle.phases.take().expect("claude exposes phases");

        let mut on_the_wire = String::new();
        while let Some(chunk) = handle.chunks.recv().await {
            on_the_wire.push_str(&chunk.expect("no error chunk in a healthy turn"));
        }
        handle.completion.await.expect("join").expect("healthy turn");

        let mut phases = Vec::new();
        while let Some(phase) = phase_rx.recv().await {
            phases.push(phase);
        }

        assert_eq!(
            on_the_wire,
            format!("我先去查一下，馬上回你。\n\n{marker}\n\n結果是 hi"),
            "工具呼叫前後的兩段文字之間要補回一個空行"
        );
        assert!(
            on_the_wire.lines().any(|l| l == marker),
            "標記沒有獨立一行，pump 會把它當內容顯示：{on_the_wire:?}"
        );
        assert!(
            phases.contains(&crate::bot::dispatcher::PhaseEvent::RunningCommand(
                "Bash".into()
            )),
            "Claude tool lifecycle must reach the shared phase abstraction: {phases:?}"
        );
    }

    #[tokio::test]
    async fn a_turn_that_ends_on_authentication_failed_gets_the_modelauth_hint() {
        use crate::bot::dispatcher::AgentDispatcher;
        use std::os::unix::fs::PermissionsExt;

        let real = include_str!("../../tests/fixtures/claude-stream-not-logged-in-2026-11-12.ndjson");
        let with_misleading_digits = real.replace("00000001-", "00052901-");
        assert_ne!(real, with_misleading_digits, "fixture 的 session id 變了，這個測試要跟著改");
        assert!(looks_like_transient_server_error(&with_misleading_digits));

        for (label, stdout) in [("原樣", real.to_string()), ("id 含 529", with_misleading_digits)] {
            let dir = TempDir::new().unwrap();
            let script = dir.path().join("claude");
            let stream = dir.path().join("stream.ndjson");
            fs::write(&stream, &stdout).unwrap();
            fs::write(
                &script,
                format!("#!/bin/sh\ncat >/dev/null\ncat '{}'\nexit 1\n", stream.display()),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

            let agent = LoadedAgent {
                handle: AgentHandle {
                    name: "probe".into(),
                    repo_path: dir.path().to_path_buf(),
                },
                boundary: BoundarySpec::default(),
                persistent_session: false,
                routing: Default::default(),
                thread_id: 0,
            };
            let d = ClaudeCliDispatcher::new().with_binary(&script);
            let mut handle = d
                .dispatch_streaming(&agent, "owner", "hi", EffortLevel::default())
                .await
                .expect("spawn");

            let mut on_the_wire = Vec::new();
            while let Some(chunk) = handle.chunks.recv().await {
                on_the_wire.push(chunk);
            }
            let err = handle
                .completion
                .await
                .expect("join")
                .expect_err("登入失效的回合不能算成功");

            assert_eq!(
                err.to_string(),
                DispatchError::Backend { agent: "probe".into(), message: AUTH_EXPIRED_HINT.into() }
                    .to_string(),
                "{label}"
            );
            assert!(
                matches!(
                    on_the_wire.as_slice(),
                    [Err(DispatchError::Backend { message, .. })] if message == AUTH_EXPIRED_HINT
                ),
                "{label}：原因要先送進頻道，不能只留給 completion：{on_the_wire:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_collected_path_reads_the_category_before_stdout_is_cut_down() {
        use std::os::unix::fs::PermissionsExt;

        let real = include_str!("../../tests/fixtures/claude-stream-not-logged-in-2026-11-12.ndjson");
        let with_misleading_digits = real.replace("00000001-", "00052901-");
        assert_ne!(real, with_misleading_digits, "fixture 的 session id 變了，這個測試要跟著改");
        let cut_down = String::from_utf8(crate::bot::partial_output::claude_envelope_from_stream_metered(
            with_misleading_digits.as_bytes(), &mut Default::default(),
        ))
        .unwrap();
        assert!(
            looks_like_transient_server_error(&cut_down),
            "縮完的那一行仍要帶著會誤導的數字，不然這個測試分不出新舊路徑"
        );
        assert_eq!(
            crate::bot::claude_stream::fatal_api_error(&cut_down),
            None,
            "縮完之後類別已經不在了——這就是為什麼要在縮之前讀"
        );

        for (label, stdout) in [("原樣", real.to_string()), ("id 含 529", with_misleading_digits)] {
            let dir = TempDir::new().unwrap();
            let script = dir.path().join("claude");
            let stream = dir.path().join("stream.ndjson");
            fs::write(&stream, &stdout).unwrap();
            fs::write(
                &script,
                format!("#!/bin/sh\ncat >/dev/null\ncat '{}'\nexit 1\n", stream.display()),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

            let agent = LoadedAgent {
                handle: AgentHandle {
                    name: "probe".into(),
                    repo_path: dir.path().to_path_buf(),
                },
                boundary: BoundarySpec::default(),
                persistent_session: false,
                routing: Default::default(),
                thread_id: 0,
            };
            let d = ClaudeCliDispatcher::new().with_binary(&script);
            let err = d
                .dispatch_inner(&agent, "owner", "hi", EffortLevel::default(), true)
                .await
                .expect_err("登入失效的回合不能算成功");

            assert_eq!(
                err.to_string(),
                DispatchError::Backend { agent: "probe".into(), message: AUTH_EXPIRED_HINT.into() }
                    .to_string(),
                "{label}"
            );
        }
    }

    fn probe_agent(dir: &TempDir) -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle {
                name: "probe".into(),
                repo_path: dir.path().to_path_buf(),
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    /// An executable fake `claude` that swallows its stdin and then runs
    /// `body`. A child `sh` writes the file, not this process: the test binary
    /// is threaded, a fork on another thread can inherit a write handle of
    /// ours, and the kernel then refuses to exec the script ("Text file busy").
    fn fake_cli(dir: &TempDir, body: &str) -> PathBuf {
        let source = dir.path().join("claude.src");
        let script = dir.path().join("claude");
        fs::write(&source, format!("#!/bin/sh\ncat >/dev/null\n{body}")).unwrap();
        let installed = std::process::Command::new("sh")
            .arg("-c")
            .arg(r#"cp "$1" "$2" && chmod 755 "$2""#)
            .arg("sh")
            .arg(&source)
            .arg(&script)
            .status()
            .expect("run sh");
        assert!(installed.success(), "could not install the fake cli");
        script
    }

    /// The event order of a turn refused by a weekly limit, made-up ids. The
    /// session id contains "529" on purpose: the old path searched the whole
    /// stdout for it and called the refusal an overload.
    const LIMIT_INIT: &str = r#"{"type":"system","subtype":"init","session_id":"00005290-0000-4000-8000-000000000000"}"#;
    const LIMIT_ERROR: &str = r#"{"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"text","text":"You've hit your Example limit"}]},"parent_tool_use_id":null,"session_id":"00005290-0000-4000-8000-000000000000","error":"rate_limit","is_api_error_message":true,"api_error_status":429}"#;
    const LIMIT_RESULT: &str = r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":429,"result":"You've hit your Example limit · resets Dec 29, 10pm (Asia/Taipei)","session_id":"00005290-0000-4000-8000-000000000000"}"#;
    const LIMIT_RETRY: &str = r#"{"type":"system","subtype":"api_retry","attempt":1,"max_retries":10,"error_status":429,"error":"rate_limit"}"#;
    const LIMIT_RESET: i64 = 4_102_495_200; // 2100-01-01 22:00 Taipei

    fn limit_event(status: &str) -> String {
        format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"{status}","resetsAt":{LIMIT_RESET},"rateLimitType":"seven_day_overage_included"}}}}"#
        )
    }

    /// A dispatcher on `model` whose fake CLI prints `lines`, exits `code`,
    /// and leaves what it was given on stdin in `<dir>/input`.
    fn limit_cli(
        dir: &TempDir,
        lines: &[&str],
        code: i32,
    ) -> (ClaudeCliDispatcher, &'static crate::bot::usage_limit::Board) {
        let stream = dir.path().join("stream.ndjson");
        fs::write(&stream, lines.join("\n") + "\n").unwrap();
        // `fake_cli` swallows stdin before the body runs, so keep a copy here.
        let script = fake_cli(dir, &format!("cat '{}'\nexit {code}\n", stream.display()));
        let keep = std::process::Command::new("sed")
            .arg("-i")
            .arg(format!("s#^cat >/dev/null#cat >'{}'#", dir.path().join("input").display()))
            .arg(&script)
            .status()
            .unwrap();
        assert!(keep.success());
        let board: &'static crate::bot::usage_limit::Board = Box::leak(Box::default());
        let mut d = ClaudeCliDispatcher::new().with_binary(&script).with_model("example");
        d.usage_board = board;
        (d, board)
    }

    /// The turn as the interactive pipeline ends it: the stream's error and
    /// the completion's, combined the way the user sees them.
    async fn streamed_outcome(d: &ClaudeCliDispatcher, dir: &TempDir) -> Result<AgentResponse, DispatchError> {
        d.dispatch_streaming(&probe_agent(dir), "owner", "hi", EffortLevel::default())
            .await
            .expect("spawn")
            .collect_response("probe")
            .await
    }

    /// Mutation checks: drop `usage_limit.observe(event)`, or the return after
    /// the exit code, and these read as an overload again.
    #[tokio::test]
    async fn a_streamed_turn_refused_by_a_usage_limit_says_so_in_plain_words() {
        let rejected = limit_event("rejected");
        for (label, lines, code) in [
            ("category and result", vec![LIMIT_INIT, &rejected, LIMIT_ERROR, LIMIT_RESULT], 1),
            ("no category line", vec![LIMIT_INIT, &rejected, LIMIT_RESULT], 1),
            ("the stream just stops", vec![LIMIT_INIT, &rejected], 1),
            ("retries, then the stream just stops", vec![LIMIT_INIT, LIMIT_RETRY, &rejected], 1),
            ("exit code 0", vec![LIMIT_INIT, &rejected, LIMIT_ERROR, LIMIT_RESULT], 0),
            ("retries first", vec![LIMIT_INIT, LIMIT_RETRY, &rejected, LIMIT_ERROR, LIMIT_RESULT], 1),
        ] {
            let dir = TempDir::new().unwrap();
            let (d, board) = limit_cli(&dir, &lines, code);
            let err = streamed_outcome(&d, &dir).await.expect_err(label);
            assert!(board.input_lines(Vendor::Claude, chrono::Utc::now()).contains("已經用完"), "{label}");
            let DispatchError::RateLimited { retry_at, .. } = &err else {
                panic!("{label}: not recognised as a usage limit: {err}");
            };
            assert_eq!(retry_at.map(|t| t.timestamp()), Some(LIMIT_RESET), "{label}");

            let shown = crate::bot::pipeline::describe_turn_failure(&err.into());
            assert!(!shown.contains("過載") && !shown.contains("沒有白話說明"), "{label}: {shown}");
            assert!(shown.contains("1/1（五）22:00（台北時間）"), "{label}: {shown}");
            assert!(shown.contains("/model"), "{label}: {shown}");
            assert!(shown.contains("https://claude.ai/settings/usage"), "{label}: {shown}");
            if lines.contains(&LIMIT_RESULT) {
                assert!(shown.contains("You've hit your Example limit"), "{label}: {shown}");
            }
        }
    }

    /// The other failures keep their own words.
    #[tokio::test]
    async fn a_turn_that_did_not_end_on_a_limit_is_not_called_one() {
        let (rejected, warning, allowed) =
            (limit_event("rejected"), limit_event("allowed_warning"), limit_event("allowed"));
        let answer = r#"{"type":"result","is_error":false,"result":"好","session_id":"s-1"}"#;
        let overloaded_result = LIMIT_RESULT.replace(":429", ":529");
        let overloaded = LIMIT_ERROR.replace("\"rate_limit\"", "\"overloaded\"").replace(":429", ":529");

        // Extra usage is on: refused by the limit, answered all the same.
        let dir = TempDir::new().unwrap();
        let (d, board) = limit_cli(&dir, &[LIMIT_INIT, &rejected, answer], 0);
        assert_eq!(streamed_outcome(&d, &dir).await.expect("an answer").text, "好");
        assert_eq!(board.input_lines(Vendor::Claude, chrono::Utc::now()), "", "it answers, so it is not used up");

        for (label, lines) in [
            ("a burst of requests", vec![LIMIT_INIT, &allowed, LIMIT_ERROR]),
            ("a burst of requests while a limit is near", vec![LIMIT_INIT, &warning, LIMIT_ERROR]),
            ("a real overload while a limit is near", vec![LIMIT_INIT, &warning, &overloaded]),
            ("a real overload after a refusal", vec![LIMIT_INIT, &rejected, &overloaded]),
            ("an overload named only by the result", vec![LIMIT_INIT, &rejected, &overloaded_result]),
            ("a crash while a limit is near", vec![LIMIT_INIT, &warning]),
        ] {
            let dir = TempDir::new().unwrap();
            let (d, _) = limit_cli(&dir, &lines, 1);
            let err = streamed_outcome(&d, &dir).await.expect_err(label);
            assert!(!crate::bot::dispatcher::is_rate_limited(&err), "{label}: {err}");
        }
    }

    /// The collected path cuts stdout down to one line; the reset time is on a
    /// line that is gone by then.
    #[tokio::test]
    async fn the_collected_path_keeps_the_reset_time_of_a_refusal() {
        let rejected = limit_event("rejected");
        for (lines, expected) in [
            (vec![LIMIT_INIT, &rejected, LIMIT_ERROR, LIMIT_RESULT], Some(LIMIT_RESET)),
            (vec![LIMIT_INIT, LIMIT_RESULT], None),
        ] {
            let dir = TempDir::new().unwrap();
            let (d, _) = limit_cli(&dir, &lines, 1);
            let err = d
                .dispatch_ephemeral(&probe_agent(&dir), "owner", "hi", EffortLevel::default())
                .await
                .expect_err("refused");
            let DispatchError::RateLimited { retry_at, raw, .. } = err else { panic!("{err}") };
            assert_eq!(retry_at.map(|t| t.timestamp()), expected);
            assert!(raw.contains("Example limit"), "{raw}");
        }
    }

    /// Both paths report a warning to the board, and the turn after it starts
    /// with the line about it. Mutation checks: drop either
    /// `note_usage_limit` call, or `input_lines` from either input.
    #[tokio::test]
    async fn a_warning_is_announced_once_and_told_to_the_next_turn_on_both_paths() {
        let warning = limit_event("allowed_warning");
        let answer = r#"{"type":"result","is_error":false,"result":"好","session_id":"s-1"}"#;
        for streaming in [true, false] {
            let dir = TempDir::new().unwrap();
            let (d, board) = limit_cli(&dir, &[LIMIT_INIT, &warning, answer], 0);
            let heard = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = heard.clone();
            board.set_notifier(std::sync::Arc::new(move |notice| sink.lock().unwrap().push(notice.text)));

            let mut inputs = Vec::new();
            for _ in 0..2 {
                let outcome = if streaming {
                    streamed_outcome(&d, &dir).await
                } else {
                    d.dispatch_ephemeral(&probe_agent(&dir), "owner", "hi", EffortLevel::default()).await
                };
                assert_eq!(outcome.expect("a warning is not a failure").text, "好");
                inputs.push(fs::read_to_string(dir.path().join("input")).unwrap());
            }
            assert!(!inputs[0].contains("快到上限"), "{}", inputs[0]);
            assert!(inputs[1].contains("快到上限") && inputs[1].contains("example"), "{}", inputs[1]);
            assert!(inputs[1].ends_with("\nhi"), "the message itself is untouched: {}", inputs[1]);
            let heard = heard.lock().unwrap();
            assert_eq!(heard.len(), 1, "streaming={streaming}: {heard:?}");
            assert!(heard[0].contains("1/1（五）22:00"), "{}", heard[0]);
        }
    }

    /// A healthy turn in which the model read a file that mentions the stale
    /// notice: init, a tool call, the tool result quoting it, then `answer`.
    fn turn_that_reads_a_file_quoting_the_stale_notice(answer: &str) -> String {
        let tool_result = serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": [{
                "type": "tool_result",
                "tool_use_id": "toolu_1",
                "content": format!("// prints `{}`", stale_notice()),
            }]},
            "parent_tool_use_id": null,
        })
        .to_string();
        [
            r#"{"type":"system","subtype":"init","session_id":"s-1"}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"message_start"},"parent_tool_use_id":null}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"Read","input":{}}},"parent_tool_use_id":null}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"message_stop"},"parent_tool_use_id":null}"#.to_string(),
            tool_result,
            r#"{"type":"stream_event","event":{"type":"message_start"},"parent_tool_use_id":null}"#.to_string(),
            serde_json::json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": answer},
                },
                "parent_tool_use_id": null,
            })
            .to_string(),
            serde_json::json!({"type": "result", "result": answer, "session_id": "s-1"})
                .to_string(),
        ]
        .join("\n")
            + "\n"
    }

    #[tokio::test]
    async fn a_tool_result_quoting_the_stale_notice_does_not_fail_a_streamed_turn() {
        let dir = TempDir::new().unwrap();
        let stream = dir.path().join("stream.ndjson");
        fs::write(
            &stream,
            turn_that_reads_a_file_quoting_the_stale_notice("查完了。"),
        )
        .unwrap();
        let script = fake_cli(&dir, &format!("cat '{}'\n", stream.display()));

        let agent = probe_agent(&dir);
        let d = ClaudeCliDispatcher::new().with_binary(&script);
        let mut handle = d
            .dispatch_streaming(&agent, "owner", "hi", EffortLevel::default())
            .await
            .expect("spawn");
        let mut on_the_wire = String::new();
        while let Some(chunk) = handle.chunks.recv().await {
            on_the_wire.push_str(&chunk.expect("no error chunk in a healthy turn"));
        }
        let response = handle
            .completion
            .await
            .expect("join")
            .expect("a quoted notice is not a stale session");
        assert_eq!(response.text, "查完了。");
        assert_eq!(on_the_wire, "查完了。");
    }

    fn ndjson(lines: &[serde_json::Value]) -> String {
        lines.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n"
    }
    fn assistant_text(t: &str) -> serde_json::Value {
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":t}]}})
    }

    /// A scheduled turn: `first`, a tool call and its result, then — only once
    /// the first piece has been delivered — `last`. The fake waits for the
    /// delivery flag, so a turn that only speaks at its end cannot pass.
    /// Returns (final reply text, pieces delivered mid-turn, whether the first
    /// piece was delivered before the turn went on).
    async fn midway_turn(first: &str, last: &str) -> (String, Vec<String>, bool) {
        use crate::bot::dispatcher::AgentDispatcher;
        let dir = TempDir::new().unwrap();
        let head = dir.path().join("head.ndjson");
        let tail = dir.path().join("tail.ndjson");
        let flag = dir.path().join("delivered");
        let seen = dir.path().join("seen");
        fs::write(&head, ndjson(&[
            serde_json::json!({"type":"system","subtype":"init","session_id":"s-1"}),
            assistant_text(first),
            serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{}}]}}),
            serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}),
        ])).unwrap();
        fs::write(&tail, ndjson(&[
            assistant_text(last),
            serde_json::json!({"type":"result","subtype":"success","is_error":false,"result":last,"session_id":"s-1"}),
        ])).unwrap();
        let script = fake_cli(&dir, &format!(
            "cat '{head}'\nn=0\nwhile [ ! -f '{flag}' ] && [ $n -lt 50 ]; do sleep 0.1; n=$((n+1)); done\n[ -f '{flag}' ] && touch '{seen}'\ncat '{tail}'\n",
            head = head.display(), tail = tail.display(), flag = flag.display(), seen = seen.display(),
        ));
        let agent = probe_agent(&dir);
        let d = ClaudeCliDispatcher::new().with_binary(&script);
        let flag2 = flag.clone();
        let (res, sent, _) = crate::bot::midway::run_with_midway(
            d.dispatch_ephemeral(&agent, "owner", "go", EffortLevel::default()),
            |_: &str| false,
            |_seg| { let f = flag2.clone(); async move { fs::write(f, "x").unwrap(); } },
        ).await;
        (res.expect("turn").text, sent, seen.exists())
    }

    #[tokio::test]
    async fn a_piece_closed_with_a_split_marker_is_delivered_before_the_turn_ends() {
        let (text, sent, before_end) = midway_turn("段1\n[KAGE_SPLIT]", "段2").await;
        assert_eq!(sent, vec!["段1\n[KAGE_SPLIT]".to_string()]);
        assert!(before_end, "第一段要在回合還在跑時就送出");
        assert_eq!(text, "段2", "最後一段留給回合末，且不含已送的段");
    }

    #[tokio::test]
    async fn a_quiet_ending_after_a_midway_piece_keeps_the_piece_and_mutes_only_the_ending() {
        let (text, sent, _) = midway_turn("成果A\n[KAGE_SPLIT]", "[KAGE_QUIET]").await;
        assert_eq!(sent.len(), 1, "中途段照送");
        assert!(crate::cron::quiet::is_quiet(&crate::cron::quiet::strip_marker(&text)), "收尾單獨是 QUIET＝不送：{text:?}");
    }

    #[tokio::test]
    async fn a_file_marker_in_a_midway_piece_travels_with_that_piece_only() {
        let marker = ["[KAGE_SEND", "_FILE: /tmp/a.txt]"].concat();
        let first = format!("做完了\n{marker}\n[KAGE_SPLIT]");
        let (text, sent, _) = midway_turn(&first, "收尾").await;
        let all = format!("{}\n{}", sent.join("\n"), text);
        assert_eq!(all.matches("[KAGE_SEND").count(), 1, "附件標記只出現一次：{all:?}");
        assert!(sent[0].contains(&marker) && !text.contains("KAGE_SEND"));
    }

    #[tokio::test]
    async fn without_a_split_marker_the_turn_speaks_once_at_the_end() {
        let (text, sent, before_end) = midway_turn("我先查一下", "全部結果").await;
        assert!(sent.is_empty(), "{sent:?}");
        assert!(!before_end);
        assert_eq!(text, "全部結果");
    }

    #[tokio::test]
    async fn an_interactive_turn_never_uses_the_outlet() {
        use crate::bot::dispatcher::AgentDispatcher;
        let dir = TempDir::new().unwrap();
        let head = dir.path().join("all.ndjson");
        fs::write(&head, ndjson(&[
            assistant_text("段1\n[KAGE_SPLIT]"),
            serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{}}]}}),
            assistant_text("段2"),
            serde_json::json!({"type":"result","subtype":"success","is_error":false,"result":"段2","session_id":"s-1"}),
        ])).unwrap();
        let script = fake_cli(&dir, &format!("cat '{}'\n", head.display()));
        let agent = probe_agent(&dir);
        let d = ClaudeCliDispatcher::new().with_binary(&script);
        let (res, sent, _) = crate::bot::midway::run_with_midway(
            d.dispatch_with_effort(&agent, "owner", "go", EffortLevel::default()),
            |_: &str| false,
            |_s| async {},
        ).await;
        res.expect("turn");
        assert!(sent.is_empty(), "非排程（非 ephemeral）回合不走中途送出：{sent:?}");
    }

    async fn reader_tail_probe(tools: usize, result: bool) -> String {
        use crate::bot::dispatcher::AgentDispatcher;
        let dir = TempDir::new().unwrap();
        let stream = dir.path().join("stream");
        let mut lines = vec![serde_json::json!({"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","id":"t","name":"Bash","input":{}}}}); tools];
        lines.push(serde_json::json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"tail"}}}));
        if result {
            lines.push(serde_json::json!({"type":"result","result":"","session_id":"s-1"}));
        }
        fs::write(&stream, ndjson(&lines)).unwrap();
        let script = fake_cli(&dir, &format!("cat '{}'\n", stream.display()));
        let d = ClaudeCliDispatcher::new().with_binary(&script);
        let mut h = d.dispatch_streaming(&probe_agent(&dir), "owner", "hi", EffortLevel::default()).await.unwrap();
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(8), h.chunks.recv()).await.expect("full phase queue");
        assert_eq!(chunk.unwrap().unwrap(), "tail");
        h.completion.await.unwrap().unwrap().text
    }

    #[tokio::test]
    async fn reader_tail_full_phase_queue() {
        assert_eq!(reader_tail_probe(100, true).await, "tail");
    }

    #[tokio::test]
    async fn reader_tail_missing_result_warns() {
        let (logs, _guard) = crate::bot::stream::test_support::capture_logs();
        assert_eq!(reader_tail_probe(0, true).await, "tail");
        assert!(!logs.take().contains("claude_missing_result"));
        assert_eq!(reader_tail_probe(0, false).await, "tail");
        assert_eq!(logs.take().matches("claude_missing_result").count(), 1);
    }

    /// A turn with background subagents emits several `result` lines and the
    /// last one is an empty string (the task-notification turn). The streamed
    /// reply must be the last result that carries text, not the empty tail
    /// and not the first answer.
    #[tokio::test]
    async fn a_streamed_turn_keeps_the_last_non_empty_result_over_a_trailing_empty_one() {
        let dir = TempDir::new().unwrap();
        let stream = dir.path().join("stream.ndjson");
        let lines = [
            serde_json::json!({"type": "system", "subtype": "init", "session_id": "s-1"}),
            serde_json::json!({"type": "result", "result": "answer A", "session_id": "s-1"}),
            serde_json::json!({"type": "result", "result": "answer B", "session_id": "s-1"}),
            serde_json::json!({"type": "result", "result": "", "session_id": "s-1"}),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        fs::write(&stream, lines).unwrap();
        let script = fake_cli(&dir, &format!("cat '{}'\n", stream.display()));

        let agent = probe_agent(&dir);
        let d = ClaudeCliDispatcher::new().with_binary(&script);
        let mut handle = d
            .dispatch_streaming(&agent, "owner", "hi", EffortLevel::default())
            .await
            .expect("spawn");
        while handle.chunks.recv().await.is_some() {}
        let response = handle
            .completion
            .await
            .expect("join")
            .expect("a turn with a trailing empty result is healthy");
        assert_eq!(response.text, "answer B");
    }

    /// The non-streaming path (cron jobs, cross-agent asks) keeps only the
    /// result envelope, so there it is the ANSWER quoting the notice that
    /// used to trip the check — and the verdict did more than fail: the retry
    /// layer ran the WHOLE turn a second time. So the fake counts its runs.
    #[tokio::test]
    async fn a_tool_result_quoting_the_stale_notice_does_not_rerun_a_batch_turn() {
        use crate::bot::dispatcher::AgentDispatcher;

        let dir = TempDir::new().unwrap();
        let stream = dir.path().join("stream.ndjson");
        let runs = dir.path().join("runs");
        let answer = format!("log 裡那一行是「{}」。", stale_notice());
        fs::write(
            &stream,
            turn_that_reads_a_file_quoting_the_stale_notice(&answer),
        )
        .unwrap();
        let script = fake_cli(
            &dir,
            &format!(
                "echo run >> '{}'\ncat '{}'\n",
                runs.display(),
                stream.display()
            ),
        );

        let agent = probe_agent(&dir);
        let d = ClaudeCliDispatcher::new().with_binary(&script);
        let response = d
            .dispatch_with_effort(&agent, "owner", "hi", EffortLevel::default())
            .await
            .expect("a quoted notice is not a stale session");
        assert_eq!(response.text, answer);
        assert_eq!(
            fs::read_to_string(&runs).unwrap().lines().count(),
            1,
            "the turn was run again as if its session had been stale"
        );
    }

    /// And the real thing still works: the CLI prints its bare notice, exits
    /// 0, and the streamed turn comes back marked stale for the caller.
    #[tokio::test]
    async fn a_bare_stale_notice_from_the_cli_still_marks_the_streamed_turn_stale() {
        let dir = TempDir::new().unwrap();
        let script = fake_cli(&dir, &format!("echo '{}'\n", stale_notice()));

        let agent = probe_agent(&dir);
        let d = ClaudeCliDispatcher::new().with_binary(&script);
        let handle = d
            .dispatch_streaming(&agent, "owner", "hi", EffortLevel::default())
            .await
            .expect("spawn");
        let err = handle
            .completion
            .await
            .expect("join")
            .expect_err("the CLI said the conversation is gone");
        assert!(err.to_string().contains(STALE_RESUME_MSG_PREFIX), "got: {err}");
    }

    // ---- merge lock ---------------------------------------------------------

    /// The command line built right here, as the CLI receives it.
    fn launch_args(d: &ClaudeCliDispatcher) -> Vec<String> {
        let dir = TempDir::new().unwrap();
        let cmd = d.base_command(&probe_agent(&dir), "sys", "stream-json");
        cmd.as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    /// Every turn is started with the merge lock's list as deny rules — in
    /// the default mode and in the mode that skips every permission check.
    #[test]
    fn merge_lock_deny_rules_are_on_every_launch_in_every_permission_mode() {
        let rules = crate::bot::merge_lock::deny_rules_for_bash_tool();
        assert!(!rules.is_empty(), "the merge lock's list is empty");
        for d in [
            ClaudeCliDispatcher::new(),
            ClaudeCliDispatcher::new().with_permission_mode(BYPASS_PERMISSION_MODE),
        ] {
            let args = launch_args(&d);
            let flag = args.iter().position(|a| a == "--disallowedTools").unwrap_or_else(|| {
                panic!("mode {}: launched without deny rules: {args:?}", d.permission_mode)
            });
            // The flag takes every value up to the next flag, so the rules
            // must follow it directly and a flag must end them.
            let values: Vec<&String> = args[flag + 1..].iter().take_while(|a| !a.starts_with("--")).collect();
            assert_eq!(values, rules.iter().collect::<Vec<_>>(), "mode {}", d.permission_mode);
            assert!(args.len() > flag + 1 + rules.len(), "nothing ends the rule list: {args:?}");
            for must in ["Bash(gh pr merge *)", "Bash(git push * develop)", "Bash(git push *:develop)"] {
                assert!(values.iter().any(|v| *v == must), "mode {}: {must} missing", d.permission_mode);
            }
        }
    }

    /// Both ways a turn runs (batch and streaming) start from that one
    /// command line; neither builds its own.
    #[test]
    fn merge_lock_no_turn_is_launched_around_the_shared_command_line() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let body: String = src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap()]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(body.matches(&["Command::", "new("].concat()).count(), 1, "one place starts the CLI");
        assert_eq!(body.matches(&["self.", "base_command("].concat()).count(), 2, "batch and streaming");
    }

    // ---- background subagents ---------------------------------------------

    /// Milliseconds the CLI is told to wait for background subagents by the
    /// command line built right here.
    fn told_to_wait(d: &ClaudeCliDispatcher) -> u64 {
        let dir = TempDir::new().unwrap();
        let cmd = d.base_command(&probe_agent(&dir), "sys", "stream-json");
        let got: Vec<_> = cmd
            .as_std()
            .get_envs()
            .filter(|(n, _)| *n == std::ffi::OsStr::new(BG_WAIT_CEILING_ENV))
            .map(|(_, v)| v.unwrap().to_string_lossy().parse().unwrap())
            .collect();
        assert_eq!(got.len(), 1, "{got:?}");
        got[0]
    }

    #[test]
    fn the_cli_is_told_to_wait_for_background_subagents_much_longer_than_its_default() {
        let ms = told_to_wait(&ClaudeCliDispatcher::new());
        assert_eq!(ms, 14_400_000, "four hours");
        assert!(ms > 600_000 * 6, "must clear the CLI default of 10 minutes by a wide margin");
        assert!(
            u128::from(ms) > crate::bot::turn_control::TURN_LIMIT.as_millis(),
            "the CLI must not give up on its subagents before the turn limit"
        );
    }

    /// A job may give its turn more time than the ordinary ceiling; the CLI
    /// still has to wait longer than the turn may run.
    #[tokio::test]
    async fn the_cli_waits_longer_than_a_job_lets_its_turn_run() {
        use crate::bot::{job_limit, turn_control::with_limit};
        let d = ClaudeCliDispatcher::new();
        let longest = with_limit(job_limit::MAX, async { told_to_wait(&d) }).await;
        assert!(u128::from(longest) > job_limit::MAX.as_millis(), "{longest}");
        let usual = with_limit(job_limit::DEFAULT, async { told_to_wait(&d) }).await;
        assert_eq!(usual, 14_400_000, "a short turn keeps the ordinary ceiling");
    }

    #[test]
    fn subagent_tail_is_added_only_when_something_is_unreported() {
        assert_eq!(subagent_wait_tail("a", 0, "reply".into()), "reply");
        let out = subagent_wait_tail("a", 2, "reply".into());
        assert!(out.starts_with("reply") && out.len() > "reply".len(), "{out}");
    }

    #[test]
    fn both_dispatch_paths_apply_the_subagent_tail() {
        // Call-site guard: the helper being right means nothing if a path
        // never calls it. Production code only, comments stripped, needle
        // assembled at run time.
        let src = include_str!("claude_cli_dispatcher.rs");
        let prod = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap()];
        let code: String = strip_block_comments(prod)
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let streaming = ["subagent_wait_tail(&agent_name, ", "unreported_subagents, body)"].concat();
        let json = ["subagent_wait_tail(&agent.handle.name, ", "unreported, reply)"].concat();
        assert!(code.contains(&streaming), "streaming path lost its call");
        assert!(code.contains(&json), "one-shot path lost its call");
        let env = ["cmd.env(BG_WAIT_", "CEILING_ENV, crate::bot::turn_control::background_ceiling(limit)"].concat();
        assert!(code.contains(&env), "base_command no longer raises the CLI wait ceiling");
    }

    #[test]
    fn the_streaming_read_loop_feeds_subagent_state_to_the_turn_budget() {
        // Call-site guard: the tracker being right means nothing if the
        // loop that reads stdout never asks it, or never tells the budget.
        let src = include_str!("claude_cli_dispatcher.rs");
        let prod = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap()];
        let code: String = strip_block_comments(prod)
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let observe = ["if let Some(running) = subagents.", "observe_change(&line)"].concat();
        let report = ["budget.", "background(running)"].concat();
        let at = code.find(&observe).expect("read loop lost the tracker call");
        let tail = &code[at + observe.len()..];
        assert!(tail.trim_start().starts_with('{'), "the report must be the body of the change check");
        assert!(tail.find(&report).expect("tracker result no longer reaches the budget") < 40, "report must follow the observe call directly");
    }

    fn strip_block_comments(src: &str) -> String {
        let (open, close) = (["/", "*"].concat(), ["*", "/"].concat());
        let mut out = String::new();
        let mut rest = src;
        while let Some(a) = rest.find(&open) {
            out.push_str(&rest[..a]);
            match rest[a..].find(&close) {
                Some(b) => rest = &rest[a + b + 2..],
                None => return out,
            }
        }
        out.push_str(rest);
        out
    }

    #[test]
    fn a_block_commented_call_does_not_satisfy_the_call_site_guard() {
        let src = ["real();\n", "/", "* subagent_wait_tail(x) ", "*", "/\nmore();"].concat();
        let code = strip_block_comments(&src);
        assert!(!code.contains("subagent_wait_tail"), "{code}");
        assert!(code.contains("real();") && code.contains("more();"));
    }

    #[tokio::test]
    async fn a_streamed_turn_with_unreported_subagents_ends_with_the_notice() {
        let dir = TempDir::new().unwrap();
        let stream = dir.path().join("stream.ndjson");
        let lines = [
            serde_json::json!({"type": "system", "subtype": "init", "session_id": "s-1"}),
            serde_json::json!({"type": "result", "result": "answer", "session_id": "s-1",
                "subagent_stats": {"spawned": 2, "completed": 1, "failed": 0,
                    "killed": {"parent": 0, "user": 0, "system": 0}}}),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        fs::write(&stream, lines).unwrap();
        let script = fake_cli(&dir, &format!("cat '{}'\n", stream.display()));
        let agent = probe_agent(&dir);
        let d = ClaudeCliDispatcher::new().with_binary(&script);
        let mut handle = d
            .dispatch_streaming(&agent, "owner", "hi", EffortLevel::default())
            .await
            .expect("spawn");
        while handle.chunks.recv().await.is_some() {}
        let response = handle.completion.await.expect("join").expect("healthy turn");
        assert!(response.text.starts_with("answer"), "{}", response.text);
        assert!(response.text.contains("1 個背景子代理"), "notice missing: {}", response.text);
    }

    #[tokio::test]
    async fn a_turn_with_several_result_lines_records_one_usage_line() {
        let dir = TempDir::new().unwrap();
        let stream = dir.path().join("stream.ndjson");
        let result = |text: &str| {
            serde_json::json!({"type": "result", "result": text, "session_id": "s-1",
                "total_cost_usd": 0.01, "usage": {"input_tokens": 5, "output_tokens": 7}})
        };
        let lines = [result("answer A"), result("answer B"), result("")]
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&stream, lines).unwrap();
        let script = fake_cli(&dir, &format!("cat '{}'\n", stream.display()));
        let agent = probe_agent(&dir);
        let d = ClaudeCliDispatcher::new().with_binary(&script);
        let log = crate::usage::test_capture::start();
        let mut handle = d
            .dispatch_streaming(&agent, "owner", "hi", EffortLevel::default())
            .await
            .expect("spawn");
        while handle.chunks.recv().await.is_some() {}
        handle.completion.await.expect("join").expect("healthy turn");
        let seen = log.seen();
        assert_eq!(seen.len(), 1, "one turn, one usage line: {}", seen.len());
        assert_eq!(seen[0].tokens.output, Some(7));
    }


    #[cfg(unix)]
    #[tokio::test]
    async fn usage_both_dispatch_paths_count_current_models_even_after_the_answer() {
        let dir = TempDir::new().unwrap();
        let stream = dir.path().join("stream.ndjson");
        let result = |index: u64, text: &str| {
            serde_json::json!({
                "type": "result", "result": text, "result_index":index, "session_id":"s",
                "modelUsage":{"prior":{"outputTokens":999}}, "total_cost_usd":99.0,
                "usage":{"input_tokens":2,"output_tokens":5},
                "model_usage_since_last_result":{"current":{"inputTokens":2,"cacheCreationInputTokens":3,
                    "cacheReadInputTokens":7,"outputTokens":5,"costUSD":0.25}}
            })
        };
        fs::write(
            &stream,
            format!("{}\n{}\n", result(0, "answer"), result(1, "")),
        )
        .unwrap();
        let script = fake_cli(&dir, &format!("cat '{}'\n", stream.display()));
        let mut agent = probe_agent(&dir);
        agent.persistent_session = true;
        let d = ClaudeCliDispatcher::new()
            .with_binary(&script)
            .with_sessions_persist_dir(dir.path().to_path_buf());
        d.write_persisted_session(&agent.handle.name, "s");
        let log = crate::usage::test_capture::start();
        let response = d
            .dispatch_inner(&agent, "owner", "hi", EffortLevel::default(), false)
            .await
            .unwrap();
        assert_eq!(response.text, "answer");
        let mut handle = d
            .dispatch_streaming(&agent, "owner", "hi", EffortLevel::default())
            .await
            .unwrap();
        while handle.chunks.recv().await.is_some() {}
        handle.completion.await.unwrap().unwrap();
        let seen = log.seen();
        assert_eq!(seen.len(), 2);
        for u in seen {
            assert_eq!(u.cost_usd, Some(0.5));
            assert_eq!(u.model.as_deref(), Some("current"));
            assert_eq!(
                (u.tokens.input, u.tokens.cached_input, u.tokens.output),
                (Some(10), Some(14), Some(10))
            );
        }
    }
}
