
#![allow(dead_code)] // Wired into config via main.rs once stable; warnings on
                    // unused fields silenced until that lands.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio::time::timeout;
use tracing::{debug, error, info, trace, warn};

use crate::bot::vendor::Vendor;
use crate::config::DispatcherKind;
use crate::agents::LoadedAgent;
use crate::bot::approval::ApprovalGate;
use crate::bot::dispatcher::{
    AgentDispatcher, AgentResponse, CompactionOutcome, ContextStatus, DispatchError,
    StreamingHandle,
};
use crate::bot::effort::EffortLevel;
use crate::permissions::{Decision, ToolKind, ToolRequest};

/// Time limit for a single turn: [`Vendor::turn_limit`], override via the
/// `KAGE_TURN_TIMEOUT_SECS` env.
pub fn default_turn_timeout() -> Duration {
    turn_timeout_from(std::env::var("KAGE_TURN_TIMEOUT_SECS").ok().as_deref())
}

fn turn_timeout_from(raw: Option<&str>) -> Duration {
    raw.and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(Vendor::turn_limit(DispatcherKind::CodexAppServer))
}

/// Refusal raised when the previous turn was asked to stop and the
/// app-server never confirmed it did. A constant so the user-facing list
/// (`failure_text`) recognises kage's own message by identity instead of
/// matching its wording.
pub(crate) const PRIOR_STOP_UNCONFIRMED_MSG: &str =
    "前一輪未確認停止，需管理者確認執行端狀態；重設對話不會解除此限制。";

/// What a thread may do on its own: write inside the agent's folder, and ask
/// for anything else. Named on every thread kage opens *and* takes up again —
/// one that leaves it out runs with the process default, no sandbox at all
/// (`sandbox_mode=danger-full-access`), and then there is nothing to ask for.
const APPROVAL_POLICY: &str = "on-request";
/// See [`APPROVAL_POLICY`].
const SANDBOX: &str = "workspace-write";

/// The name this vendor's answers are stored under (`permissions/<agent>.yaml`).
const VENDOR_IN_STORE: &str = "codex";

/// Who answers codex's permission requests unless `CODEX_APPROVALS_REVIEWER`
/// says otherwise: codex's own reviewer model, the counterpart of claude's
/// auto mode. `user` sends them to kage, which asks a person with a card.
pub const DEFAULT_APPROVALS_REVIEWER: &str = "auto_review";

fn approvals_reviewer_from(raw: Option<&str>) -> &'static str {
    match raw.map(str::trim) {
        Some(r) if r.eq_ignore_ascii_case("user") => "user",
        _ => DEFAULT_APPROVALS_REVIEWER,
    }
}

/// Start of the message of a turn codex's reviewer stopped, so the
/// user-facing list (`failure_text`) recognises kage's own words.
pub(crate) const REVIEW_STOPPED_PREFIX: &str = "自動審核連續擋下它想做的事，這一輪被停掉了。";

/// Something codex's reviewer would not let this turn do.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Refusal {
    what: String,
    risk: &'static str,
}

/// What kind of thing the reviewer judged, in one short line. Never what it
/// was given: arguments and typed text can carry credentials, a path can give
/// something away, and this goes to the log and may be posted in the chat. The
/// whole action and the reviewer's reason are in codex's own session file.
fn reviewed_action(action: &Value) -> String {
    const MAX_CHARS: usize = 45;
    let text = |key: &str| action.get(key).and_then(Value::as_str).unwrap_or_default();
    let run = |program: Option<String>| match program {
        Some(program) => format!("執行 `{program}`"),
        None => "執行一個指令".to_string(),
    };
    let full = match text("type") {
        "command" => run(program_of(text("command"))),
        "execve" => run(program_name(text("program"))),
        "writeStdin" => "輸入文字到執行中的程式".to_string(),
        "applyPatch" => format!("改 {} 個檔案", action.get("files").and_then(Value::as_array).map_or(0, Vec::len)),
        "networkAccess" => format!("連到 {}", text("host")),
        "mcpToolCall" => format!("用 {} 的 {}", text("server"), text("toolName")),
        "requestPermissions" => "要更多權限".to_string(),
        other => other.to_string(),
    };
    if full.chars().count() <= MAX_CHARS {
        return full;
    }
    full.chars().take(MAX_CHARS).chain(['…']).collect()
}

/// Which program a shell command runs: its kind (`git push`, `bash
/// scripts/job.sh`) where kage knows one, else the bare program name. `None`
/// when it cannot be told without risking to show part of a value.
fn program_of(command: &str) -> Option<String> {
    let inner = crate::bot::approval::unwrap_shell_command(command).unwrap_or_else(|| command.to_string());
    if let Some(kind) = crate::permissions::kind::shell_kind(&inner) {
        return Some(kind);
    }
    program_name(inner.split_whitespace().find(|w| !is_plain_assignment(w))?)
}

/// `NAME=value` in front of a command, where the value ends with the word. One
/// that is quoted, escaped or computed may go on in the next word, so it is not
/// stepped over — and, not being a name either, leaves the command unnamed.
fn is_plain_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, value)| {
        !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && value.chars().all(|c| c.is_ascii_alphanumeric() || "._-+/:,@%=".contains(c))
    })
}

/// `/usr/bin/rm` → `rm`; `None` unless the whole word is plainly a path.
fn program_name(word: &str) -> Option<String> {
    let name = word.rsplit('/').next().unwrap_or_default();
    let plain = word.chars().all(|c| c.is_ascii_alphanumeric() || "._-+/".contains(c));
    (plain && !name.is_empty()).then(|| name.to_string())
}

/// The reviewer's risk level in words.
fn risk_in_words(level: Option<&str>) -> &'static str {
    match level {
        Some("low") => "風險低",
        Some("medium") => "風險中",
        Some("high") => "風險高",
        Some("critical") => "風險極高",
        _ => "沒有說風險多高",
    }
}

/// What a person reads for a turn the reviewer stopped. Complete in itself — a
/// chat, a scheduled job, a pipeline stage and the nightly report each show it
/// their own way — and short enough for the tightest of them, which keeps 300
/// characters of the whole error. The last refusals are the ones that stopped
/// the turn.
fn review_stopped_message(refused: &[Refusal]) -> String {
    const LISTED: usize = 3;
    let mut out = String::from(REVIEW_STOPPED_PREFIX);
    let earlier = refused.len().saturating_sub(LISTED);
    for r in &refused[earlier..] {
        out.push_str(&format!("\n・{}（{}）", r.what, r.risk));
    }
    if earlier > 0 {
        out.push_str(&format!("\n・之前還有 {earlier} 個"));
    }
    out.push_str("\n要做的話，先問它是哪一件，明講同意，再請它做一次；風險極高的還是會擋。");
    out
}

/// Pending response slot keyed by JSON-RPC request id.
type PendingResponses = Arc<Mutex<HashMap<u64, oneshot::Sender<JsonRpcResponse>>>>;

/// Active delta channels keyed by threadId — reader task forwards every
/// `AgentMessageDeltaNotification` here for the matching thread.
type ActiveTurns = Arc<Mutex<HashMap<String, mpsc::Sender<Result<String, DispatchError>>>>>;

/// Codex wire role for an `agentMessage`. Missing/unknown values deliberately
/// fall back to `FinalAnswer` so older app-server builds keep the pre-existing
/// single-stream behavior instead of hiding the reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentMessagePhase {
    Commentary,
    FinalAnswer,
}

impl AgentMessagePhase {
    fn from_wire(value: Option<&str>) -> Self {
        match value {
            Some("commentary") => Self::Commentary,
            _ => Self::FinalAnswer,
        }
    }
}

#[derive(Debug, Default)]
struct ThreadMessageItems {
    completion_seen: bool,
    compacting: bool,
    control: Option<Arc<crate::bot::turn_control::Control>>,
    turn_id: Option<String>,
    phases: HashMap<String, AgentMessagePhase>,
    streamed: HashMap<String, String>,
    last_commentary_item: Option<String>,
    last_final_item: Option<String>,
    /// What codex's reviewer refused during this turn.
    refused: Vec<Refusal>,
}

/// Per-thread `item.id → phase` state. `item/started` establishes the role,
/// delta notifications carry only `itemId`, and `item/completed` supplies the
/// authoritative full text used to backfill any missing suffix.
type ActiveMessageItems = Arc<Mutex<HashMap<String, ThreadMessageItems>>>;
/// #86 v1: per-thread phase channel. Reader pushes [`PhaseEvent`]s,
/// dispatch consumer (pipeline drain task) forwards to observer.
type ActivePhases =
    Arc<Mutex<HashMap<String, mpsc::Sender<crate::bot::dispatcher::PhaseEvent>>>>;

/// Agent → threadId cache. Avoids re-creating a thread for each turn so
/// codex's prompt cache (already paid for) stays hot across turns.
type ThreadCache = Arc<Mutex<HashMap<String, String>>>;

/// Ephemeral (cron / maintenance) threadId → agent name.
///
/// `dispatch_ephemeral` deliberately keeps its single-use thread OUT of
/// [`ThreadCache`] (see v0.0.13 session isolation — an ephemeral thread must
/// never be reused for a real conversation turn). But the approval reader still
/// needs to resolve `threadId → agent` when codex asks for approval mid
/// ephemeral turn (e.g. the nightly memory `git push` → network → approval
/// request). Without this side map the reader falls back to `<unknown>`, which
/// then misses the agent's cwd / unrestricted lists and the request wrongly
/// falls through to Ask → timeout → DenyOnce.
///
/// Entries live only for the duration of one ephemeral turn — inserted right
/// after the thread is created and removed on every exit path (success, error,
/// timeout) so the map never leaks. Cleanup is guaranteed by
/// [`EphemeralTurnGuard`]'s `Drop`.
///
/// A **std** Mutex (not tokio) so the guard's synchronous `Drop` can remove the
/// entry, and the reader's sync `reverse_lookup_agent` can `try_lock` it. Only
/// ever locked briefly for insert / get / remove — never across an `.await`.
type EphemeralThreads = Arc<std::sync::Mutex<HashMap<String, String>>>;

/// RAII guard that removes an ephemeral thread_id → agent entry from
/// [`EphemeralThreads`] when dropped, so every exit path of
/// `dispatch_ephemeral` (success, error, timeout, panic) cleans up without a
/// scattered `remove` at each `return`.
struct EphemeralTurnGuard {
    map: EphemeralThreads,
    thread_id: String,
}

impl Drop for EphemeralTurnGuard {
    fn drop(&mut self) {
        if let Ok(mut m) = self.map.lock() {
            m.remove(&self.thread_id);
        }
        // PR-G: a single-use thread's usage book would otherwise grow by one
        // entry per scheduled turn, forever (review round 2, P2).
        crate::usage::codex_thread_forget(&self.thread_id);
    }
}

/// A request-local observer: old completed turns cannot satisfy a new wait.
#[derive(Clone, Debug, Default)]
struct CompactionProgress {
    turn_id: Option<String>,
    item_id: Option<String>,
    item_done: bool,
    outcome: Option<bool>,
}
type CompactionWatches = Arc<std::sync::Mutex<HashMap<String, watch::Sender<CompactionProgress>>>>;
struct CompactionWatch {
    watches: CompactionWatches,
    thread_id: String,
    rx: watch::Receiver<CompactionProgress>,
}
impl Drop for CompactionWatch {
    fn drop(&mut self) { self.watches.lock().unwrap().remove(&self.thread_id); }
}
struct InputChannels {
    delta: mpsc::Receiver<Result<String, DispatchError>>,
    commentary: mpsc::Receiver<Result<String, DispatchError>>,
    phases: mpsc::Receiver<crate::bot::dispatcher::PhaseEvent>,
    reasoning: mpsc::Receiver<Result<String, DispatchError>>,
}

type ThreadTokens = Arc<std::sync::Mutex<HashMap<String, ContextStatus>>>;

/// Parse a `thread/tokenUsage/updated` notification into
/// `(threadId, ContextStatus)`. Returns `None` when `threadId`,
/// `tokenUsage.last.totalTokens`, or `tokenUsage.modelContextWindow`
/// (nullable per the v2 schema) is absent — without the window we can't
/// compute a fill ratio, so the agent is simply never proactively compacted.
fn parse_token_usage(params: &Value) -> Option<(String, ContextStatus)> {
    let tid = params.get("threadId")?.as_str()?.to_string();
    let usage = params.get("tokenUsage")?;
    // `total` is lifetime/session-cumulative accounting. It only grows, even
    // after Codex has compacted its active context, so using it here makes
    // every later turn look permanently full. `last` is the current turn's
    // context accounting and is the field the proactive compaction gate needs.
    let used = usage.get("last")?.get("totalTokens")?.as_u64()?;
    let window = usage.get("modelContextWindow")?.as_u64()?;
    Some((
        tid,
        ContextStatus {
            used_tokens: used,
            window_tokens: window,
        },
    ))
}

#[derive(Debug, PartialEq, Eq)]
enum ErrorScope {
    /// `willRetry=true` — codex will retry internally. Turn stays
    /// in `active` map; we just log the error kind for visibility.
    RetryablePending { thread_id: String, kind: String },
    /// `willRetry=false` — codex giving up on this turn. Drained
    /// from `active`; backend error sent to the dispatcher channel.
    Fatal { thread_id: String, kind: String },
    /// `threadId` present but no matching live turn (already
    /// completed, or stale). No-op besides logging.
    ScopedMissing(String),
    /// No `threadId` in params. Pre-#97 we drained ALL active turns
    /// here; now we leave them alone (codex retries transient
    /// errors itself; truly hung turns hit `turn_timeout`).
    Unscoped,
}

/// Extract a short typed name for the error kind from codex's
/// `error.codexErrorInfo` field. Per schema, it's `oneOf`:
/// either a plain string enum (`"contextWindowExceeded"`, ...) or
/// an object with a single key (e.g. `{"httpConnectionFailed": {...}}`).
///
/// We return the variant name only — the inner status code etc. can
/// stay in the raw `message` log line. Useful for grep / metrics.
fn extract_codex_error_kind(err: &Value) -> String {
    let Some(info) = err.get("codexErrorInfo") else {
        return "unknown".to_string();
    };
    if let Some(s) = info.as_str() {
        return s.to_string();
    }
    if let Some(obj) = info.as_object() {
        if let Some(key) = obj.keys().next() {
            return key.clone();
        }
    }
    "unknown".to_string()
}

/// #97 + #99 — handle a codex `error` JSON-RPC notification.
///
/// Returns `(scope, message)`:
/// - `scope` describes the lifecycle decision (see [`ErrorScope`]).
/// - `message` is the human-readable error string copied from
///   `params.error.message` or `"unknown error"` when absent.
async fn handle_error_notification(
    params: &Value,
    active: &ActiveTurns,
    phases: &ActivePhases,
) -> (ErrorScope, String) {
    let err_obj = params.get("error");
    let msg = err_obj
        .and_then(|e| e.get("message"))
        .and_then(|v| v.as_str())
        .or_else(|| params.get("message").and_then(|v| v.as_str()))
        .unwrap_or("unknown error")
        .to_string();
    let kind = err_obj
        .map(extract_codex_error_kind)
        .unwrap_or_else(|| "unknown".to_string());

    let Some(tid) = params.get("threadId").and_then(|v| v.as_str()) else {
        return (ErrorScope::Unscoped, msg);
    };
    let tid_owned = tid.to_string();

    // #99 — schema says `willRetry` is required, but defend against
    // protocol drift. Missing → conservative default = treat as
    // fatal (matches old pre-#99 behavior so existing turns that
    // would have been failed still get failed). True → don't drain.
    let will_retry = params
        .get("willRetry")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if will_retry {
        // Codex will retry. Don't touch active/phases — channel
        // stays alive so the next delta / turn/completed lands.
        return (
            ErrorScope::RetryablePending {
                thread_id: tid_owned,
                kind,
            },
            msg,
        );
    }

    // Fatal path: drain channels + send backend error.
    let removed = {
        let mut guard = active.lock().await;
        guard.remove(&tid_owned)
    };
    {
        let mut pguard = phases.lock().await;
        pguard.remove(&tid_owned);
    }
    if let Some(tx) = removed {
        let _ = tx
            .send(Err(DispatchError::Backend {
                agent: "<app-server>".into(),
                message: format!("server error notification ({kind}): {msg}"),
            }))
            .await;
        (
            ErrorScope::Fatal {
                thread_id: tid_owned,
                kind,
            },
            msg,
        )
    } else {
        (ErrorScope::ScopedMissing(tid_owned), msg)
    }
}

#[derive(Debug, Serialize)]
struct JsonRpcRequest<'a> {
    jsonrpc: &'a str,
    id: u64,
    method: &'a str,
    params: Value,
}

#[derive(Debug, Deserialize)]
struct JsonRpcResponse {
    #[allow(dead_code)]
    #[serde(default)]
    jsonrpc: String,
    #[allow(dead_code)]
    id: u64,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<JsonRpcErrorBody>,
}

#[derive(Debug, Deserialize, Clone)]
struct JsonRpcErrorBody {
    #[allow(dead_code)]
    code: i32,
    message: String,
}

/// Late-bound approval gate. Set after [`BotServices`] is built via
/// [`CodexAppServerDispatcher::set_approval_gate`]; the reader task
/// loops on it (Option = None) until then. While None, every
/// approval request the reader sees falls back to `auto_decline`
/// (Phase 3.0 behaviour).
type ApprovalGateSlot = Arc<Mutex<Option<Arc<dyn ApprovalGate>>>>;

/// A persistent `codex app-server` connection.
#[derive(Clone)]
pub struct CodexAppServerDispatcher {
    /// JSON-RPC request id counter — monotonically increasing.
    next_id: Arc<AtomicU64>,
    /// stdin writer task; we send serialized request strings to it.
    stdin_tx: mpsc::Sender<String>,
    /// Outstanding requests waiting for matching responses.
    pending: PendingResponses,
    /// Per-thread delta forwarders. Reader task pushes deltas here; the
    /// `dispatch_streaming` future drains them on the caller side.
    active_turns: ActiveTurns,
    compactions: CompactionWatches,
    uncertain_turns: Arc<Mutex<HashMap<String, String>>>,
    /// General and a bound topic may share one conversation. Hold until completion.
    conversation_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// Codex `commentary` messages. Kept out of `active_turns` so progress is
    /// rendered as one message and never enters review, markers, or memory.
    active_commentary: ActiveTurns,
    /// Per-thread agent-message item roles and accumulated text.
    active_message_items: ActiveMessageItems,
    /// #86 v1: per-thread phase event forwarders. Reader task on
    /// `item/started` / `item/completed` translates `item.type` into a
    /// [`PhaseEvent`] and pushes here; the pipeline drains them in a
    /// separate task and calls `observer.on_phase` so the scratchpad
    /// can update with phase-specific status text.
    active_phases: ActivePhases,
    active_reasoning: ActiveTurns,
    /// agent_name → threadId cache for thread reuse.
    threads: ThreadCache,
    /// Ephemeral threadId → agent name for cron / maintenance turns. Kept
    /// separate from `threads` so an ephemeral thread is never reused for a
    /// conversation turn (v0.0.13 isolation) while the approval reader can
    /// still reverse-lookup the agent behind an in-flight ephemeral turn.
    ephemeral_threads: EphemeralThreads,
    /// threadId → latest context-window fill (compaction). Reader populates
    /// it from `thread/tokenUsage/updated`; `context_status` reads it via a
    /// non-blocking `try_lock` on `threads` to map agent → threadId.
    thread_tokens: ThreadTokens,
    /// threadId → pending fixed-context refresh. Values are sentinels: the
    /// newest instructions and memory are read only when the next turn starts.
    /// Manual/automatic completion notifications coalesce; no extra model turn.
    pending_reinject: Arc<std::sync::Mutex<HashMap<String, String>>>,
    /// Resolved model from `~/.codex/config.toml` (config-derived label
    /// for the reply tag; the actual model used per call comes back in
    /// the TurnStartResponse.turn.model field when available).
    model_label_value: String,
    /// Keep the child handle alive — dropping it would terminate the
    /// app-server. Used at shutdown for graceful exit.
    _child: Arc<Mutex<Child>>,
    /// The executable `new` started, and the process it became — what the
    /// CLI version watch compares with what is installed now.
    binary: std::path::PathBuf,
    pid: Option<u32>,
    /// Per-turn timeout (defaults to 300s).
    turn_timeout: Duration,
    /// Who answers permission requests ([`DEFAULT_APPROVALS_REVIEWER`]).
    approvals_reviewer: &'static str,
    /// R24 Phase 3.1 — admin-supplied approval gate, populated by
    /// `set_approval_gate` after main.rs has wired the bot config.
    approval_gate: ApprovalGateSlot,
    threads_persist_dir: Option<std::path::PathBuf>,
    model_override: Option<String>,
    roles: std::collections::HashMap<String, crate::config::RoleSpec>,
    sibling_agents: std::sync::Arc<Vec<crate::agents::LoadedAgent>>,
    /// #71: name of the supervisor agent — when the current agent's
    /// name matches, the refusal rule is omitted from the topology
    /// block (supervisor is cross-cutting by design).
    supervisor_agent_name: Option<String>,
    /// Name of the instance's main agent (`RoutingConfig::main_agent`), named
    /// by the shared cross-domain rule. Set from config in production; empty
    /// only in bare test setups.
    main_agent: String,
}

impl CodexAppServerDispatcher {
    /// Spawn `codex app-server --listen stdio://`, run the initialize
    /// handshake, and start the reader task. Returns once the handshake
    /// completes successfully.
    pub async fn new(binary: impl AsRef<std::path::Path>) -> Result<Self, DispatchError> {
        let mut cmd = Command::new(binary.as_ref());
        Vendor::stamp_author(&mut cmd, DispatcherKind::CodexAppServer);
        cmd.arg("-c")
            .arg("model_reasoning_summary=none")
            .arg("-c")
            // kage owns tool approval itself. On Ubuntu 24.04, Codex's
            // default bubblewrap sandbox can fail before kage-layer
            // approval gets a chance to decide.
            .arg("sandbox_mode=danger-full-access")
            .arg("app-server")
            .arg("--listen")
            .arg("stdio://")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| DispatchError::Backend {
            agent: "<app-server>".into(),
            message: format!("spawn codex app-server: {e}"),
        })?;

        let pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| DispatchError::Backend {
            agent: "<app-server>".into(),
            message: "child stdin missing".into(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| DispatchError::Backend {
            agent: "<app-server>".into(),
            message: "child stdout missing".into(),
        })?;
        let stderr = child.stderr.take();

        let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(32);
        let pending: PendingResponses = Arc::new(Mutex::new(HashMap::new()));
        let active_turns: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let compactions: CompactionWatches = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let active_commentary: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let active_message_items: ActiveMessageItems = Arc::new(Mutex::new(HashMap::new()));
        let active_phases: ActivePhases = Arc::new(Mutex::new(HashMap::new()));
        let active_reasoning: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let thread_tokens: ThreadTokens = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let pending_reinject: Arc<std::sync::Mutex<HashMap<String, String>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));

        // Writer task: serialize stdin writes so two callers can't
        // interleave a single JSON message across two write_all calls.
        let mut stdin_writer = stdin;
        tokio::spawn(async move {
            while let Some(line) = stdin_rx.recv().await {
                if let Err(e) = stdin_writer.write_all(line.as_bytes()).await {
                    error!(target: "kage::app_server", error = %e, "stdin write failed");
                    break;
                }
                if !line.ends_with('\n') {
                    let _ = stdin_writer.write_all(b"\n").await;
                }
                let _ = stdin_writer.flush().await;
            }
        });

        // Reader task: demux responses (by id), server-initiated requests
        // (id+method — codex asking us for approval), and notifications
        // (method only). Server requests for tool / file / patch
        // approvals are forwarded to the [`ApprovalGate`] once it's
        // been wired in; until then we fall back to auto-decline so
        // codex never hangs.
        let compactions_for_reader = compactions.clone();
        let pending_for_reader = pending.clone();
        let active_for_reader = active_turns.clone();
        let commentary_for_reader = active_commentary.clone();
        let message_items_for_reader = active_message_items.clone();
        let phases_for_reader = active_phases.clone();
        let reasoning_for_reader = active_reasoning.clone();
        let tokens_for_reader = thread_tokens.clone();
        let stdin_tx_for_reader = stdin_tx.clone();
        let approval_gate: ApprovalGateSlot = Arc::new(Mutex::new(None));
        let approval_gate_for_reader = approval_gate.clone();
        let pending_reinject_for_reader = pending_reinject.clone();
        let threads: ThreadCache = Arc::new(Mutex::new(HashMap::new()));
        let threads_for_reader = threads.clone();
        let ephemeral_threads: EphemeralThreads =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let ephemeral_for_reader = ephemeral_threads.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            loop {
                let line = match reader.next_line().await {
                    Ok(Some(l)) => l,
                    Ok(None) => {
                        warn!(target: "kage::app_server", "stdout closed; reader exiting");
                        break;
                    }
                    Err(e) => {
                        error!(target: "kage::app_server", error = %e, "stdout read failed");
                        break;
                    }
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let parsed: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        warn!(target: "kage::app_server", error = %e, raw = %trimmed, "JSON parse failed");
                        continue;
                    }
                };
                let has_method = parsed.get("method").is_some();
                let has_id = parsed.get("id").is_some();
                if has_method && has_id {
                    // Server-initiated request → we must respond with
                    // the same id. Phase 3.1: if a gate is wired,
                    // forward to it; otherwise auto-decline (Phase 3.0
                    // fallback for boot-time / mis-config).
                    let id = parsed.get("id").cloned().unwrap_or(Value::Null);
                    let method = parsed
                        .get("method")
                        .and_then(|m| m.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let params = parsed.get("params").cloned().unwrap_or(Value::Null);

                    let gate = approval_gate_for_reader.lock().await.clone();
                    let asked = gate.and_then(|gate| {
                        // Reverse-lookup agent name from threadId so the
                        // gate knows which agent's TG thread to ping.
                        let agent = params
                            .get("threadId")
                            .and_then(|v| v.as_str())
                            .and_then(|tid| {
                                reverse_lookup_agent(
                                    &threads_for_reader,
                                    &ephemeral_for_reader,
                                    tid,
                                )
                            })
                            .unwrap_or_else(|| "<unknown>".to_string());
                        // Recorded, not used: what codex itself would whitelist for
                        // this command. kage derives its own "kind" per agent
                        // (permissions::kind); this line is evidence for comparing
                        // the two later.
                        if let Some(proposal) = proposed_execpolicy_amendment(&params) {
                            info!(
                                target: "kage::app_server",
                                agent = %agent,
                                proposal = %proposal,
                                "codex proposed an execpolicy amendment (logged only)"
                            );
                        }
                        build_tool_request(&agent, &method, &params).map(|req| (gate, req))
                    });
                    match asked {
                        Some((gate, req)) => {
                            let control = match params.get("threadId").and_then(Value::as_str) {
                                Some(tid) => message_items_for_reader.lock().await
                                    .get(tid).and_then(|state| state.control.clone()),
                                None => None,
                            };
                            tokio::spawn(answer_approval_request(
                                gate, req, control, id, method, stdin_tx_for_reader.clone(),
                            ));
                        }
                        None => {
                            let result = Self::auto_decline_response(&method, &params);
                            reply_to_server_request(&stdin_tx_for_reader, id, result).await;
                        }
                    }
                } else if has_id {
                    // Response → match by id.
                    let resp: JsonRpcResponse = match serde_json::from_value(parsed) {
                        Ok(r) => r,
                        Err(e) => {
                            warn!(target: "kage::app_server", error = %e, "response shape unexpected");
                            continue;
                        }
                    };
                    let mut guard = pending_for_reader.lock().await;
                    if let Some(tx) = guard.remove(&resp.id) {
                        let _ = tx.send(resp);
                    } else {
                        debug!(target: "kage::app_server", id = resp.id, "stray response (no pending)");
                    }
                } else if let Some(method) = parsed.get("method").and_then(|m| m.as_str()) {
                    // Notification → check if it's a delta or completion
                    // for a turn we care about.
                    let params = parsed.get("params").cloned().unwrap_or(Value::Null);
                    let is_ephemeral =
                        params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .is_some_and(|tid| {
                                ephemeral_for_reader
                                    .lock()
                                    .ok()
                                    .is_some_and(|m| m.contains_key(tid))
                            });
                    if !is_ephemeral {
                        Self::note_compaction(&pending_reinject_for_reader, method, &params);
                    }
                    Self::route_notification(
                        &active_for_reader,
                        &commentary_for_reader,
                        &message_items_for_reader,
                        &phases_for_reader,
                        &reasoning_for_reader,
                        &tokens_for_reader,
                        method,
                        &params,
                    ).await;
                    // Publish completion only after old routes are retired: a
                    // woken retry may immediately install its fresh channels.
                    Self::observe_compaction(&compactions_for_reader, method, &params);
                }
            }
            compactions_for_reader.lock().unwrap().clear();
        });

        // Drain stderr to the tracing log so codex problems surface in
        // kage's own log without buffering up indefinitely.
        if let Some(stderr) = stderr {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    // Codex app-server debug-spews enormous HTTP / Cloudflare
                    // challenge HTML to stderr. Promote only lines that look
                    // like real warnings/errors to a visible log level; the
                    // rest sit at trace (off by default) so kage.log stays
                    // legible.
                    let lower = line.to_ascii_lowercase();
                    if lower.contains("error") || lower.contains("warn") {
                        warn!(target: "kage::app_server::stderr", "{line}");
                    } else {
                        trace!(target: "kage::app_server::stderr", "{line}");
                    }
                }
            });
        }

        let dispatcher = Self {
            next_id: Arc::new(AtomicU64::new(1)),
            uncertain_turns: Arc::new(Mutex::new(HashMap::new())),
            conversation_locks: Arc::new(Mutex::new(HashMap::new())),
            stdin_tx,
            pending,
            active_turns,
            compactions,
            active_commentary,
            active_message_items,
            active_phases,
            active_reasoning,
            threads,
            ephemeral_threads,
            thread_tokens,
            pending_reinject,
            model_label_value: super::codex_cli_dispatcher::read_codex_default_model(
                &super::codex_cli_dispatcher::codex_config_path_pub(),
            )
            .unwrap_or_else(|| "codex".to_string()),
            _child: Arc::new(Mutex::new(child)),
            binary: binary.as_ref().to_path_buf(),
            pid,
            turn_timeout: default_turn_timeout(),
            approvals_reviewer: approvals_reviewer_from(std::env::var("CODEX_APPROVALS_REVIEWER").ok().as_deref()),
            approval_gate,
            threads_persist_dir: None,
            model_override: None,
            roles: std::collections::HashMap::new(),
            sibling_agents: std::sync::Arc::new(Vec::new()),
            supervisor_agent_name: None,
            main_agent: String::new(),
        };

        // Initialize handshake.
        let init_params = json!({
            "clientInfo": {"name": "kage", "version": crate::VERSION},
            "capabilities": {"experimentalApi": true},
        });
        let _resp = dispatcher
            .send_request("initialize", init_params)
            .await
            .map_err(|e| DispatchError::Backend {
                agent: "<app-server>".into(),
                message: format!("initialize: {e}"),
            })?;
        info!(target: "kage::app_server", "codex app-server initialized");
        dispatcher.refresh_quota_now().await;
        dispatcher.refresh_model_list().await;
        Ok(dispatcher)
    }

    /// Ask the app-server for the account's current limits and cache them.
    ///
    /// Best effort by design: a failure here must never stop a dispatch, so
    /// it warns and returns. Declared in
    /// [`crate::bot::vendor::QuotaSource::AppServerRequest`], which is what
    /// the vendor-contract test checks against.
    /// Ask the app-server which models this account may select, and cache it.
    ///
    /// Declared by [`crate::bot::vendor::ModelSource::AppServerRequest`]; the
    /// vendor-contract test checks that this call exists.
    pub async fn refresh_model_list(&self) -> usize {
        match self.send_request("model/list", serde_json::json!({})).await {
            Ok(v) => {
                let models = crate::bot::model_live::from_codex_model_list(&v);
                let n = models.len();
                crate::bot::model_live::record(crate::bot::vendor::Vendor::Codex, models);
                n
            }
            Err(e) => {
                warn!(target: "kage::app_server", error = %e, "model/list failed");
                0
            }
        }
    }

    pub async fn refresh_quota_now(&self) -> bool {
        match self
            .send_request("account/rateLimits/read", serde_json::json!({}))
            .await
        {
            Ok(v) => {
                if let Some(q) = crate::bot::quota::from_codex(&v) {
                    crate::bot::quota::record(crate::bot::quota::VENDOR_CODEX, q);
                    true
                } else {
                    warn!(
                        target: "kage::app_server",
                        "account/rateLimits/read returned a shape quota::from_codex could not read"
                    );
                    false
                }
            }
            Err(e) => {
                warn!(target: "kage::app_server", error = %e, "account/rateLimits/read failed");
                false
            }
        }
    }

    /// Build the JSON-RPC `result` body for a server-initiated approval
    /// request when no gate is wired. Logs prominently so the operator
    /// can see what codex would want to do, then declines so codex
    /// continues from the model's text output instead of hanging.
    fn auto_decline_response(method: &str, params: &Value) -> Value {
        warn!(
            target: "kage::app_server::approval",
            method,
            "codex requested approval — auto-declining (Phase 3.1 will wire TG approval); raw params follow"
        );
        debug!(
            target: "kage::app_server::approval",
            method,
            params = %params,
            "approval request details"
        );
        match method {
            // codex v2 protocol — uses `"decline"` / `"cancel"` / `"accept"`.
            "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/permissions/requestApproval"
            | "item/tool/requestUserInput" => json!({ "decision": "decline" }),
            // codex legacy v1 — uses `"denied"` / `"approved"` / `"abort"`.
            "execCommandApproval" | "applyPatchApproval" => {
                json!({ "decision": "denied" })
            }
            "mcpServer/elicitation/request" => json!({ "action": "decline" }),
            _ => json!({ "decision": "decline" }),
        }
    }

    async fn emit_agent_message_text(
        active: &ActiveTurns,
        commentary: &ActiveTurns,
        message_items: &ActiveMessageItems,
        thread_id: &str,
        item_id: &str,
        text: &str,
    ) {
        if text.is_empty() {
            return;
        }

        let (phase, payload) = {
            let mut all = message_items.lock().await;
            let thread = all.entry(thread_id.to_string()).or_default();
            let phase = thread
                .phases
                .get(item_id)
                .copied()
                .unwrap_or(AgentMessagePhase::FinalAnswer);
            let last = match phase {
                AgentMessagePhase::Commentary => &mut thread.last_commentary_item,
                AgentMessagePhase::FinalAnswer => &mut thread.last_final_item,
            };
            let new_item = last.as_deref() != Some(item_id);
            let needs_separator = new_item && last.is_some();
            if new_item {
                *last = Some(item_id.to_string());
            }
            thread
                .streamed
                .entry(item_id.to_string())
                .or_default()
                .push_str(text);
            let payload = if needs_separator {
                format!("\n\n{text}")
            } else {
                text.to_string()
            };
            (phase, payload)
        };

        let sender = match phase {
            AgentMessagePhase::Commentary => commentary.lock().await.get(thread_id).cloned(),
            AgentMessagePhase::FinalAnswer => {
                // Closing this sender lets the pipeline finish/flush the one
                // progress message before it starts consuming final deltas.
                commentary.lock().await.remove(thread_id);
                active.lock().await.get(thread_id).cloned()
            }
        };
        if let Some(tx) = sender {
            let _ = tx.send(Ok(payload)).await;
        }
    }

    /// Both protocol completion shapes are supported; started events never
    /// consume or trigger a refresh. No extra model turn is created here.
    fn note_compaction(
        pending: &Arc<std::sync::Mutex<HashMap<String, String>>>,
        method: &str,
        params: &Value,
    ) {
        let completed = method == "thread/compacted"
            || (method == "item/completed"
                && params.pointer("/item/type").and_then(Value::as_str)
                    == Some("contextCompaction"));
        if completed {
            if let Some(tid) = params.get("threadId").and_then(Value::as_str) {
                if let Ok(mut m) = pending.lock() {
                    m.entry(tid.to_owned()).or_default();
                }
            }
        }
    }

    fn take_compaction(
        pending: &Arc<std::sync::Mutex<HashMap<String, String>>>,
        tid: &str,
    ) -> bool {
        pending
            .lock()
            .ok()
            .is_some_and(|mut m| m.remove(tid).is_some())
    }

    async fn route_notification(
        active: &ActiveTurns,
        commentary: &ActiveTurns,
        message_items: &ActiveMessageItems,
        phases: &ActivePhases,
        reasoning: &ActiveTurns,
        thread_tokens: &ThreadTokens,
        method: &str,
        params: &Value,
    ) {
        use crate::bot::dispatcher::PhaseEvent;
        // Method names follow the codex v2 protocol exactly (verified from
        // `codex app-server generate-json-schema` output):
        //   item/agentMessage/delta → params has {delta, itemId, threadId, turnId}
        //   turn/completed          → params has {threadId, turn}
        //   error                   → params has {message, …}
        //   item/started            → params has {item, threadId, turnId, startedAtMs}
        //                             item.type ∈ {userMessage, reasoning,
        //                             agentMessage, commandExecution,
        //                             fileChange, ...}
        //
        // We key per-thread (one turn-in-flight per thread by our
        // serialization contract). On delta → push to channel. On
        // completion → drop the channel sender so pump finishes.
        // #86 v1: also translate item/started → PhaseEvent and push to
        // active_phases[threadId] so the pipeline-side observer can
        // update the scratchpad with phase-specific status text.
        async fn emit_phase(phases: &ActivePhases, tid: &str, phase: PhaseEvent) {
            let guard = phases.lock().await;
            if let Some(tx) = guard.get(tid) {
                // Progress is best-effort. A slow UI must never stop the shared
                // JSON-RPC reader from receiving answers or control replies.
                let _ = tx.try_send(phase);
            }
        }
        if let Some(tid) = params.get("threadId").and_then(Value::as_str) {
            let mut states = message_items.lock().await;
            if let Some(state) = states.get_mut(tid) {
                if state.compacting && state.turn_id.is_none()
                    && params.pointer("/item/type").and_then(Value::as_str) != Some("contextCompaction") {
                    return;
                }
                let incoming = params.get("turnId").and_then(Value::as_str)
                    .or_else(|| params.pointer("/turn/id").and_then(Value::as_str));
                if let (Some(expected), Some(got)) = (&state.turn_id, incoming) {
                    if expected != got { return; }
                }
                if let Some(id) = incoming { state.turn_id.get_or_insert_with(|| id.into()); }
                if matches!(method, "item/started" | "item/completed" | "turn/diff/updated")
                    || (method.starts_with("item/") && method.ends_with("Delta") && params.get("delta").and_then(Value::as_str).is_some_and(|v| !v.is_empty()))
                    || (method == "item/agentMessage/delta" && params.get("delta").and_then(Value::as_str).is_some_and(|v| !v.is_empty())) {
                    if let Some(c) = &state.control { c.activity(); }
                }
            }
        }
        match method {
            "turn/started" => crate::usage::codex_bind_turn(params),
            "model/rerouted" => crate::usage::codex_rerouted(params),
            "thread/tokenUsage/updated" => {
                // PR-G: cumulative totals for the per-turn usage line.
                if let Some(tid) = params.get("threadId").and_then(|v| v.as_str()) {
                    crate::usage::codex_note_total(tid, params);
                }
                if let Some((tid, status)) = parse_token_usage(params) {
                    if let Ok(mut guard) = thread_tokens.lock() {
                        guard.insert(tid, status);
                    }
                }
            }
            "item/agentMessage/delta" => {
                let Some(tid) = params.get("threadId").and_then(|v| v.as_str()) else {
                    return;
                };
                let Some(item_id) = params.get("itemId").and_then(|v| v.as_str()) else {
                    return;
                };
                let Some(delta) = params.get("delta").and_then(|v| v.as_str()) else {
                    return;
                };
                Self::emit_agent_message_text(
                    active,
                    commentary,
                    message_items,
                    tid,
                    item_id,
                    delta,
                )
                .await;
            }
            "item/reasoning/summaryTextDelta" => {
                let Some(tid) = params.get("threadId").and_then(|v| v.as_str()) else {
                    return;
                };
                let Some(delta) = params
                    .get("delta")
                    .or_else(|| params.get("text"))
                    .and_then(|v| v.as_str())
                else {
                    return;
                };
                tracing::info!(target: "kage::app_server", thread = %tid, bytes = delta.len(), "💭 reasoning summary delta");
                let guard = reasoning.lock().await;
                if let Some(tx) = guard.get(tid) {
                    let _ = tx.send(Ok(delta.to_string())).await;
                }
            }
            "item/started" => {
                let Some(tid) = params.get("threadId").and_then(|v| v.as_str()) else {
                    return;
                };
                let Some(item) = params.get("item") else { return; };
                let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if item_type == "agentMessage" {
                    if let Some(item_id) = item.get("id").and_then(|v| v.as_str()) {
                        let phase = AgentMessagePhase::from_wire(
                            item.get("phase").and_then(|v| v.as_str()),
                        );
                        message_items
                            .lock()
                            .await
                            .entry(tid.to_string())
                            .or_default()
                            .phases
                            .insert(item_id.to_string(), phase);
                        if phase == AgentMessagePhase::FinalAnswer {
                            // Unblock the sequential TG pump before the first
                            // final delta arrives; otherwise a full final
                            // channel could deadlock behind progress.
                            commentary.lock().await.remove(tid);
                        }
                    }
                }
                if item_type == "agentMessage" {
                    reasoning.lock().await.remove(tid);
                }
                if matches!(item_type, "commandExecution" | "fileChange" | "mcpToolCall" | "webSearch" | "dynamicToolCall")
                    && let Some(action) = super::vendor::Vendor::action_started(
                        crate::config::DispatcherKind::CodexAppServer,
                        item.get("id").and_then(|v| v.as_str()),
                    )
                {
                    emit_phase(phases, tid, action).await;
                }
                let phase = match item_type {
                    "reasoning" => Some(PhaseEvent::Reasoning),
                    "agentMessage" => Some(PhaseEvent::WritingReply),
                    "commandExecution" => {
                        let cmd = item.get("command").and_then(|v| v.as_str()).unwrap_or("");
                        let short = if cmd.chars().count() > 60 {
                            let head: String = cmd.chars().take(60).collect();
                            format!("{head}…")
                        } else {
                            cmd.to_string()
                        };
                        // Sniff intent: curl/wget/http → WebSearch; rest → RunningCommand.
                        let trimmed = cmd.trim_start();
                        if trimmed.starts_with("curl ")
                            || trimmed.starts_with("wget ")
                            || trimmed.contains("https://")
                            || trimmed.contains("http://")
                        {
                            Some(PhaseEvent::WebSearch(short))
                        } else {
                            Some(PhaseEvent::RunningCommand(short))
                        }
                    }
                    "fileChange" => {
                        let path = item
                            .get("path")
                            .and_then(|v| v.as_str())
                            .unwrap_or("<file>")
                            .to_string();
                        Some(PhaseEvent::WritingFile(path))
                    }
                    _ => None,
                };
                if let Some(p) = phase {
                    emit_phase(phases, tid, p).await;
                }
            }
            "item/completed" => {
                // Optional: emit Idle so scratchpad can revert to "thinking"
                // between tool calls. For now we only mark the WritingReply
                // → Idle transition (so it doesn't sit on "✏️ 寫回覆中" after
                // the message stream finished).
                let Some(tid) = params.get("threadId").and_then(|v| v.as_str()) else {
                    return;
                };
                let item = params.get("item");
                let item_type = item
                    .and_then(|i| i.get("type"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if item_type == "agentMessage" {
                    if let (Some(item_id), Some(final_text)) = (
                        item.and_then(|i| i.get("id")).and_then(|v| v.as_str()),
                        item.and_then(|i| i.get("text")).and_then(|v| v.as_str()),
                    ) {
                        let phase_from_completion = item
                            .and_then(|i| i.get("phase"))
                            .and_then(|v| v.as_str())
                            .map(|value| AgentMessagePhase::from_wire(Some(value)));
                        let streamed = {
                            let mut all = message_items.lock().await;
                            let thread = all.entry(tid.to_string()).or_default();
                            let phase = phase_from_completion
                                .or_else(|| thread.phases.get(item_id).copied())
                                .unwrap_or(AgentMessagePhase::FinalAnswer);
                            thread.phases.insert(item_id.to_string(), phase);
                            thread.streamed.get(item_id).cloned().unwrap_or_default()
                        };
                        if let Some(suffix) = final_text.strip_prefix(&streamed) {
                            Self::emit_agent_message_text(
                                active,
                                commentary,
                                message_items,
                                tid,
                                item_id,
                                suffix,
                            )
                            .await;
                        } else if final_text != streamed {
                            warn!(
                                target: "kage::app_server",
                                thread_id = %tid,
                                item_id,
                                streamed_bytes = streamed.len(),
                                final_bytes = final_text.len(),
                                "agentMessage completed text diverged from streamed deltas"
                            );
                        }
                    }
                }
                if matches!(item_type, "commandExecution" | "fileChange") {
                    // Tool finished; revert to generic thinking until next phase fires.
                    emit_phase(phases, tid, PhaseEvent::Idle).await;
                }
            }
            // codex's reviewer judged a request nobody was asked about.
            "item/autoApprovalReview/completed" => {
                let Some(tid) = params.get("threadId").and_then(Value::as_str) else { return; };
                let of = |key: &str| params.pointer(&format!("/review/{key}")).and_then(Value::as_str);
                let what = params.get("action").map(reviewed_action).unwrap_or_default();
                let (status, risk) = (of("status").unwrap_or("?"), of("riskLevel"));
                info!(
                    target: "kage::app_server",
                    thread_id = %tid, status, risk = risk.unwrap_or("?"), what = %what,
                    "codex reviewed a permission request"
                );
                if status == "denied" {
                    if let Some(state) = message_items.lock().await.get_mut(tid) {
                        state.refused.push(Refusal { what, risk: risk_in_words(risk) });
                    }
                }
            }
            // Said again, with the outcome, by the event above.
            "item/autoApprovalReview/started" | "guardianWarning" => {
                debug!(target: "kage::app_server", method, "automatic review notice");
            }
            "turn/completed" => {
                if let Some(tid) = params.get("threadId").and_then(|v| v.as_str()) {
                    // PR-G: close this turn's usage line.
                    crate::usage::codex_turn_completed(tid);
                    let refused = match message_items.lock().await.get_mut(tid) {
                        Some(state) => {
                            state.completion_seen = true;
                            std::mem::take(&mut state.refused)
                        }
                        None => Vec::new(),
                    };
                    // After a few refusals in a row codex stops the turn and
                    // says only "interrupted": no text, no error. Say why.
                    let stopped_by_reviewer = !refused.is_empty()
                        && params.pointer("/turn/status").and_then(Value::as_str) == Some("interrupted");
                    let sender = active.lock().await.remove(tid); // dropping tx closes channel
                    if let (Some(tx), true) = (sender, stopped_by_reviewer) {
                        let _ = tx.send(Err(DispatchError::Backend {
                            agent: "<app-server>".into(),
                            message: review_stopped_message(&refused),
                        })).await;
                    }
                    commentary.lock().await.remove(tid);
                    // #86 v1: also close the phase channel so the
                    // pipeline drain task can finish.
                    let mut pguard = phases.lock().await;
                    pguard.remove(tid);
                    // Step 3: close the reasoning channel too so the 💭 pump
                    // finishes and the answer pump can start.
                    let mut rguard = reasoning.lock().await;
                    rguard.remove(tid);
                }
            }
            "error" => {
                let (scope, msg) =
                    handle_error_notification(params, active, phases).await;
                if let ErrorScope::Fatal { ref thread_id, .. } = scope {
                    commentary.lock().await.remove(thread_id);
                    // Keep terminal evidence until the waiter distinguishes completion from failure.
                }
                match scope {
                    ErrorScope::RetryablePending { thread_id, kind } => warn!(
                        target: "kage::app_server",
                        thread_id = %thread_id,
                        error_kind = %kind,
                        error = %msg,
                        "codex error notification — willRetry=true, leaving turn alive (#99)"
                    ),
                    ErrorScope::Fatal { thread_id, kind } => warn!(
                        target: "kage::app_server",
                        thread_id = %thread_id,
                        error_kind = %kind,
                        error = %msg,
                        "codex error notification — willRetry=false, failed turn (#99)"
                    ),
                    ErrorScope::ScopedMissing(tid) => warn!(
                        target: "kage::app_server",
                        thread_id = %tid,
                        error = %msg,
                        "codex error notification — threadId not in active map (already completed?) — no-op (#97)"
                    ),
                    ErrorScope::Unscoped => warn!(
                        target: "kage::app_server",
                        error = %msg,
                        "codex error notification without threadId — not draining active turns (was too aggressive pre-#97). Active turns will run to completion or turn_timeout."
                    ),
                }
            }
            _ => {
                // #86 v1 probe: dump item.type so we can see what tool
                // kind each item/started / item/completed wraps. Once we
                // have a table of (item.type → user-facing phase), we
                // wire specific scratchpad updates and revert this log.
                let item_type = params
                    .get("item")
                    .and_then(|i| i.get("type").or_else(|| i.get("kind")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let item_keys = params
                    .get("item")
                    .and_then(|i| i.as_object())
                    .map(|o| o.keys().cloned().collect::<Vec<_>>().join(","))
                    .unwrap_or_default();
                if method == "account/rateLimits/updated"
                    && let Some(q) = crate::bot::quota::from_codex(&params)
                {
                    crate::bot::quota::record(crate::bot::quota::VENDOR_CODEX, q);
                    return;
                }
                info!(
                    target: "kage::app_server",
                    method,
                    params_keys = %params.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default(),
                    item_type,
                    item_keys = %item_keys,
                    "unhandled notification (probe — will route to scratchpad soon)"
                );
            }
        }
    }

    const CONTROL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

    /// Upper bound for a request that carries a model turn.
    ///
    /// Turns legitimately run for minutes, so this is generous. It exists
    /// only so that "forever" is never an option.
    const TURN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45 * 60);

    /// Control-plane requests: quota, model list, compaction, session setup.
    async fn send_request(&self, method: &str, params: Value) -> Result<Value, String> {
        self.send_request_within(method, params, Self::CONTROL_TIMEOUT)
            .await
    }

    /// Requests that wrap a model turn and are allowed to take minutes.
    async fn send_turn_request(&self, method: &str, params: Value) -> Result<Value, String> {
        self.send_request_within(method, params, Self::TURN_TIMEOUT)
            .await
    }

    async fn send_request_within(
        &self,
        method: &str,
        params: Value,
        limit: std::time::Duration,
    ) -> Result<Value, String> {
        self.send_request_tracked(method, params, limit, None).await
    }

    async fn send_request_tracked(
        &self, method: &str, params: Value, limit: Duration,
        sent_id: Option<&AtomicU64>,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = JsonRpcRequest {
            jsonrpc: "2.0",
            id,
            method,
            params,
        };
        let line = serde_json::to_string(&req).map_err(|e| format!("serialize: {e}"))?;

        // Wait for capacity before registering. Cancellation while queued has
        // sent nothing and cannot leave either a pending slot or a remote turn.
        let permit = self.stdin_tx.reserve().await
            .map_err(|_| "writer channel closed".to_string())?;
        let (tx, rx) = oneshot::channel::<JsonRpcResponse>();
        self.pending.lock().await.insert(id, tx);
        // No await between enqueue and the receipt: select cannot cancel in
        // between. Once queued, remote execution is possible, even before reply.
        permit.send(line);
        if let Some(sent) = sent_id { sent.store(id + 1, Ordering::Release); }

        let resp = match tokio::time::timeout(limit, rx).await {
            Ok(r) => r.map_err(|_| "response channel dropped (server died?)".to_string())?,
            Err(_) => {
                // Drop the slot so a late answer cannot resolve a caller that
                // has already given up.
                self.pending.lock().await.remove(&id);
                warn!(
                    target: "kage::app_server",
                    method,
                    secs = limit.as_secs(),
                    "app-server did not answer in time — giving up on this request"
                );
                return Err(format!("{method} timed out after {}s", limit.as_secs()));
            }
        };
        if let Some(err) = resp.error {
            return Err(format!("server error {}: {}", err.code, err.message));
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }

    async fn lock_conversation(&self, agent: &str)
        -> Result<tokio::sync::OwnedMutexGuard<()>, DispatchError> {
        let budget = crate::bot::turn_control::Budget::new(crate::bot::turn_control::limit_or(self.turn_timeout));
        let lock = self.conversation_locks.lock().await.entry(agent.into())
            .or_insert_with(|| Arc::new(Mutex::new(()))).clone();
        tokio::select! {
            biased;
            _ = budget.stopped() => Err(if budget.control.as_ref().is_some_and(|c| c.cancelled()) {
                DispatchError::Cancelled(agent.into())
            } else { DispatchError::Timeout(agent.into()) }),
            guard = lock.lock_owned() => Ok(guard),
        }
    }

    async fn check_turn_control(&self, _tid: &str, agent: &str) -> Result<(), DispatchError> {
        crate::bot::turn_control::check(agent)?;
        let stalled = self.uncertain_turns.lock().await.get(agent).cloned();
        if let Some(tid) = stalled {
            let complete = self.active_message_items.lock().await.get(&tid).is_some_and(|s| s.completion_seen);
            if complete {
                self.uncertain_turns.lock().await.remove(agent);
                self.clear_turn_routes(&tid).await;
            } else {
                return Err(DispatchError::Backend { agent: agent.into(), message: PRIOR_STOP_UNCONFIRMED_MSG.into() });
            }
        }
        Ok(())
    }

    async fn close_turn_channels(&self, tid: &str) {
        self.active_turns.lock().await.remove(tid);
        self.active_commentary.lock().await.remove(tid);
        self.active_phases.lock().await.remove(tid);
        self.active_reasoning.lock().await.remove(tid);
    }

    async fn clear_turn_routes(&self, tid: &str) {
        self.close_turn_channels(tid).await;
        self.active_message_items.lock().await.remove(tid);
    }

    async fn interrupt_turn(&self, tid: &str, agent: &str, control: Option<&Arc<crate::bot::turn_control::Control>>) -> DispatchError {
        let id = self.active_message_items.lock().await.get(tid).and_then(|s| s.turn_id.clone());
        let mut result = if self.active_message_items.lock().await.get(tid).is_some_and(|s| s.completion_seen) { Ok(()) }
        else if let Some(id) = id {
            let stop = async {
                self.send_request("turn/interrupt", json!({"threadId": tid, "turnId": id})).await?;
                while !self.active_message_items.lock().await.get(tid).is_some_and(|s| s.completion_seen) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Ok::<_, String>(())
            };
            timeout(Duration::from_secs(10), stop).await.unwrap_or_else(|_| Err("未收到停止完成通知".into()))
        } else { Err("尚未取得本輪 turnId，無法確認中斷".into()) };
        // Completion can race with an RPC rejection or the interrupt timeout.
        if self.active_message_items.lock().await.get(tid).is_some_and(|s| s.completion_seen) { result = Ok(()); }
        if let Err(reason) = result {
            self.uncertain_turns.lock().await.insert(agent.into(), tid.into());
            self.close_turn_channels(tid).await;
            return DispatchError::StopUnconfirmed { agent: agent.into(), message: reason };
        }
        self.clear_turn_routes(tid).await;
        if control.is_some_and(|c| c.cancelled()) { DispatchError::Cancelled(agent.into()) }
        else { DispatchError::Timeout(agent.into()) }
    }

    fn compact_busy(message: &str) -> bool {
        message == "server error -32603: failed to submit turn input: ActiveTurnNotSteerable { turn_kind: Compact }"
    }

    fn watch_compaction(&self, tid: &str) -> CompactionWatch {
        let (tx, rx) = watch::channel(CompactionProgress::default());
        self.compactions.lock().unwrap().insert(tid.into(), tx);
        CompactionWatch { watches: self.compactions.clone(), thread_id: tid.into(), rx }
    }

    fn observe_compaction(watches: &CompactionWatches, method: &str, params: &Value) {
        let Some(tid) = params.get("threadId").and_then(Value::as_str) else { return };
        let Some(turn) = params.get("turnId").and_then(Value::as_str)
            .or_else(|| params.pointer("/turn/id").and_then(Value::as_str)) else { return };
        let watches = watches.lock().unwrap();
        let Some(tx) = watches.get(tid) else { return };
        tx.send_modify(|state| {
            if state.outcome.is_some() { return; }
            let item = params.pointer("/item/type").and_then(Value::as_str) == Some("contextCompaction");
            if (item && matches!(method, "item/started" | "item/completed")) || method == "thread/compacted" {
                let id = params.pointer("/item/id").and_then(Value::as_str);
                if state.turn_id.as_deref().is_some_and(|known| known != turn) { return; }
                if state.item_id.as_deref().is_some_and(|known| id.is_some_and(|id| id != known)) { return; }
                state.turn_id = Some(turn.into());
                if let Some(id) = id { state.item_id = Some(id.into()); }
                if method != "item/started" { state.item_done = true; }
            } else if method == "turn/completed" && state.turn_id.as_deref() == Some(turn) {
                state.outcome = Some(state.item_done && params.pointer("/turn/status").and_then(Value::as_str) == Some("completed"));
            }
        });
    }

    async fn wait_compaction(&self, watch: &mut CompactionWatch,
        agent: &str, budget: &crate::bot::turn_control::Budget) -> Result<(), DispatchError> {
        let wait = async {
            loop {
                if let Some(ok) = watch.rx.borrow().outcome {
                    return if ok { Ok(()) } else { Err(DispatchError::Backend {
                        agent: agent.into(), message: "Codex 壓縮未成功完成，未重送輸入".into() }) };
                }
                watch.rx.changed().await.map_err(|_| DispatchError::Backend {
                    agent: agent.into(), message: "Codex 連線已關閉，未確認壓縮完成，未重送輸入".into() })?;
            }
        };
        tokio::select! {
            biased;
            _ = budget.stopped() => Err(if budget.control.as_ref().is_some_and(|c| c.cancelled()) {
                DispatchError::Cancelled(agent.into())
            } else { DispatchError::Timeout(agent.into()) }),
            result = wait => result,
        }
    }

    /// Who answers this agent's permission requests. Somebody who answered
    /// "never" to one was promised never: kage keeps those answers and codex's
    /// reviewer would not look them up, so that agent's requests keep coming
    /// to kage.
    async fn reviewer_for(&self, agent: &str) -> &'static str {
        let gate = self.approval_gate.lock().await.clone();
        match gate {
            Some(gate) if gate.has_denials(agent, VENDOR_IN_STORE).await => "user",
            _ => self.approvals_reviewer,
        }
    }

    /// A rejected input has not started. Retry only that explicit rejection,
    /// once, after its observed compaction turn completes. New channels prevent
    /// prior compact-turn errors/deltas from contaminating the accepted answer.
    async fn start_input(&self, agent: &LoadedAgent, tid: &str, source_role: &str,
        text: &str, effort: EffortLevel, budget: &crate::bot::turn_control::Budget,
    ) -> Result<InputChannels, DispatchError> {
        for attempt in 0..2 {
            self.check_turn_control(tid, &agent.handle.name).await?;
            let mut compact = self.watch_compaction(tid);
            let (prompt, restore_on_unsent) = self.build_turn_input(agent, tid, source_role, text);
            let (tx, delta) = mpsc::channel(64);
            self.active_turns.lock().await.insert(tid.into(), tx);
            let (tx, commentary) = mpsc::channel(64);
            self.active_commentary.lock().await.insert(tid.into(), tx);
            let (tx, phases) = mpsc::channel(32);
            self.active_phases.lock().await.insert(tid.into(), tx);
            let (tx, reasoning) = mpsc::channel(64);
            self.active_reasoning.lock().await.insert(tid.into(), tx);
            self.active_message_items.lock().await.insert(tid.into(), ThreadMessageItems {
                control: crate::bot::turn_control::current(), ..Default::default()
            });
            crate::usage::codex_turn_started(tid, &agent.handle.name, Some(self.model_label_value.clone()));
            let params = json!({"threadId":tid, "input":[{"type":"text","text":prompt}],
                "effort":Self::effort_to_app_server(effort),
                // On the turn, not the thread: a resumed thread keeps the
                // reviewer it was started with.
                "approvalsReviewer":self.reviewer_for(&agent.handle.name).await});
            match self.controlled_start(tid, &agent.handle.name, budget,
                "turn/start", params, Self::TURN_TIMEOUT, restore_on_unsent).await {
                Ok(()) => return Ok(InputChannels { delta, commentary, phases, reasoning }),
                Err(e) => {
                    crate::usage::codex_turn_abandoned(tid);
                    if restore_on_unsent || !matches!(e, DispatchError::Cancelled(_) | DispatchError::Timeout(_)) {
                        self.pending_reinject.lock().unwrap().entry(tid.into()).or_default();
                    }
                    if attempt == 0 && matches!(&e, DispatchError::Backend { message, .. } if Self::compact_busy(message)) {
                        info!(target: "kage::app_server", agent=%agent.handle.name, thread_id=tid,
                            "input rejected during compaction; waiting before one retry");
                        self.wait_compaction(&mut compact, &agent.handle.name, budget).await?;
                    } else { return Err(e); }
                }
            }
        }
        unreachable!("second start returns its result")
    }

    async fn controlled_start(
        &self, tid: &str, agent: &str, budget: &crate::bot::turn_control::Budget,
        method: &str, params: Value, limit: Duration, restore_on_unsent: bool,
    ) -> Result<(), DispatchError> {
        let sent = AtomicU64::new(0);
        // Keep the already-enqueued request alive when stop wins the select.
        // Its response may be the only source of the ID needed to interrupt it.
        let start = self.send_request_tracked(method, params, limit, Some(&sent));
        tokio::pin!(start);
        tokio::select! {
            biased;
            _ = budget.stopped() => {
                let receipt = sent.load(Ordering::Acquire);
                if receipt == 0 {
                    if restore_on_unsent {
                        self.pending_reinject.lock().unwrap().entry(tid.into()).or_default();
                    }
                    self.clear_turn_routes(tid).await;
                    return Err(if budget.control.as_ref().is_some_and(|c| c.cancelled()) {
                        DispatchError::Cancelled(agent.into())
                    } else { DispatchError::Timeout(agent.into()) });
                }
                let needs_id = self.active_message_items.lock().await.get(tid)
                    .is_some_and(|state| state.turn_id.is_none() && !state.completion_seen);
                if needs_id {
                    match timeout(Duration::from_secs(10), &mut start).await {
                        Ok(Ok(response)) => {
                            if let Some(state) = self.active_message_items.lock().await.get_mut(tid) {
                                if let Some(id) = response.pointer("/turn/id").and_then(Value::as_str) {
                                    state.turn_id = Some(id.into());
                                }
                            }
                        }
                        Ok(Err(message)) if message.starts_with("server error ") => {
                            let known = self.active_message_items.lock().await.get(tid)
                                .is_some_and(|state| state.turn_id.is_some());
                            if !known {
                                // A definitive start rejection means no remote work.
                                if restore_on_unsent {
                                    self.pending_reinject.lock().unwrap().entry(tid.into()).or_default();
                                }
                                self.clear_turn_routes(tid).await;
                                return Err(if budget.control.as_ref().is_some_and(|c| c.cancelled()) {
                                    DispatchError::Cancelled(agent.into())
                                } else { DispatchError::Timeout(agent.into()) });
                            }
                        }
                        _ => {} // Missing acknowledgement remains an unconfirmed stop.
                    }
                }
                self.pending.lock().await.remove(&(receipt - 1));
                Err(self.interrupt_turn(tid, agent, budget.control.as_ref()).await)
            },
            result = &mut start => match result {
                Ok(response) => {
                    if let Some(state) = self.active_message_items.lock().await.get_mut(tid) {
                        if let Some(id) = response.pointer("/turn/id").and_then(Value::as_str) { state.turn_id = Some(id.into()); }
                    }
                    Ok(())
                }
                Err(message) => {
                    // This prefix is produced only by send_request_within's JSON-RPC
                    // error response path, never by a transport/response timeout.
                    let known = self.active_message_items.lock().await.get(tid).and_then(|s| s.turn_id.as_ref()).is_some();
                    if sent.load(Ordering::Acquire) == 0 || (message.starts_with("server error ") && !known) || Self::compact_busy(&message) {
                        self.clear_turn_routes(tid).await;
                        return Err(DispatchError::Backend { agent: agent.into(), message });
                    }
                    // A transport failure can leave accepted work running remotely.
                    let stopped = self.interrupt_turn(tid, agent, budget.control.as_ref()).await;
                    if matches!(stopped, DispatchError::StopUnconfirmed { .. }) { return Err(stopped); }
                    Err(DispatchError::Backend { agent: agent.into(), message: format!("turn/start: {message}; {stopped}") })
                }
            }
        }
    }

    pub fn with_threads_persist_dir(mut self, dir: std::path::PathBuf) -> Self {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            warn!(
                target: "kage::app_server",
                error = %e,
                dir = %dir.display(),
                "failed to create threads persist dir — thread/resume disabled"
            );
        } else {
            self.threads_persist_dir = Some(dir);
        }
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        let m = model.into();
        self.model_label_value = m.clone();
        self.model_override = Some(m);
        self
    }

    pub fn with_roles(
        mut self,
        roles: std::collections::HashMap<String, crate::config::RoleSpec>,
    ) -> Self {
        self.roles = roles;
        self
    }

    pub fn with_topology(
        mut self,
        agents: std::sync::Arc<Vec<crate::agents::LoadedAgent>>,
        supervisor_agent_name: Option<String>,
    ) -> Self {
        self.sibling_agents = agents;
        self.supervisor_agent_name = supervisor_agent_name;
        self
    }

    /// Set the instance's main agent name (see the `main_agent` field).
    pub fn with_main_agent(mut self, main_agent: impl Into<String>) -> Self {
        self.main_agent = main_agent.into();
        self
    }

    /// Read persisted thread_id for `agent` from disk. Returns `None`
    /// when no persist dir is configured (test setup) or the file
    /// doesn't exist (first dispatch ever for this agent).
    fn read_persisted_thread(&self, agent_name: &str) -> Option<String> {
        let dir = self.threads_persist_dir.as_ref()?;
        let path = dir.join(format!("{agent_name}.txt"));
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

    /// Write `thread_id` to `<dir>/<agent>.txt`. Best-effort —
    /// failure is logged but doesn't break the dispatch (in-memory
    /// cache still works, only restart-resume is lost for this
    /// agent until the file write succeeds on a later turn).
    fn write_persisted_thread(&self, agent_name: &str, thread_id: &str) {
        let Some(dir) = self.threads_persist_dir.as_ref() else {
            return;
        };
        let path = dir.join(format!("{agent_name}.txt"));
        if let Err(e) = std::fs::write(&path, thread_id) {
            warn!(
                target: "kage::app_server",
                error = %e,
                agent = agent_name,
                path = %path.display(),
                "failed to persist thread_id — restart-resume disabled for this agent"
            );
        }
    }

    async fn ensure_thread_for(&self, agent: &LoadedAgent) -> Result<String, DispatchError> {
        {
            let guard = self.threads.lock().await;
            if let Some(tid) = guard.get(&agent.handle.name) {
                return Ok(tid.clone());
            }
        }

        // Phase 2: try persisted thread_id → thread/resume first.
        if let Some(persisted_id) = self.read_persisted_thread(&agent.handle.name) {
            let resume_params = json!({ "threadId": persisted_id,
                "approvalPolicy": APPROVAL_POLICY,
                "sandbox": SANDBOX,
                "developerInstructions": self.build_developer_instructions(agent) });
            match self.send_request("thread/resume", resume_params).await {
                Ok(resp) => {
                    crate::usage::codex_thread_model(&persisted_id, &resp);
                    // Resume succeeded — codex restored the thread from
                    // disk. Use the same id going forward.
                    info!(
                        target: "kage::app_server",
                        agent = %agent.handle.name,
                        thread_id = %persisted_id,
                        "resumed persistent thread (cross-restart memory continuity)"
                    );
                    self.threads
                        .lock()
                        .await
                        .insert(agent.handle.name.clone(), persisted_id.clone());
                    return Ok(persisted_id);
                }
                Err(e) => {
                    // Resume failed — codex's local store may have
                    // garbage-collected the thread, or kage's persisted
                    // id is from a different codex install. Fall through
                    // to thread/start (which will overwrite the persisted id).
                    warn!(
                        target: "kage::app_server",
                        agent = %agent.handle.name,
                        thread_id = %persisted_id,
                        error = %e,
                        "thread/resume failed — falling back to thread/start (will create fresh thread)"
                    );
                }
            }
        }

        let developer_instructions = self.build_developer_instructions(agent);
        // R24 Phase 3.0: codex must route every tool use through us via
        // approval requests instead of running tools sandbox-side.
        // `approvalPolicy = "on-request"` is what triggers codex to send
        // its `item/*/requestApproval` JSON-RPC requests. Our reader
        // intercepts those (in the spawn() above) and currently
        // auto-declines — Phase 3.1 will route them through
        // `ApprovalPool` for live TG admin approval. With auto-decline
        // codex backs off cleanly instead of hanging on
        // `CreateProcessAsUserW failed: 5`.
        let mut params = json!({
            "cwd": agent.handle.repo_path.to_string_lossy(),
            "approvalPolicy": APPROVAL_POLICY,
            "sandbox": SANDBOX,
        });
        if !developer_instructions.is_empty() {
            params["developerInstructions"] = json!(developer_instructions);
        }
        // #51: when the dispatcher was built with `with_model`, propagate
        // the model into thread/start so /model picker selections actually
        // reach codex instead of being silently swallowed.
        if let Some(model) = &self.model_override {
            params["model"] = json!(model);
        }
        // Audit follow-up #61 (C-1 research): pass a per-agent
        // prompt_cache_key so OpenAI's auto-cache routes identical
        // prefixes to the same partition instead of cache-busting
        // across agents that happen to share boilerplate. Cheap (~5
        // bytes wire), measurable upside (better hit rate when
        // multiple agents fire close together).
        params["promptCacheKey"] = json!(format!("kage-agent:{}", agent.handle.name));
        let resp = self
            .send_request("thread/start", params)
            .await
            .map_err(|e| DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: format!("thread/start: {e}"),
            })?;
        let tid = resp
            .get("thread")
            .and_then(|t| t.get("id"))
            .and_then(|i| i.as_str())
            .ok_or_else(|| DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: format!("thread/start response shape: {resp}"),
            })?
            .to_string();
        info!(
            target: "kage::app_server",
            agent = %agent.handle.name,
            thread_id = %tid,
            "created persistent thread"
        );
        // PR-G: a brand-new thread starts at zero usage — that is the
        // baseline. A resumed thread has none until its first tokenUsage.
        crate::usage::codex_thread_fresh(&tid);
        crate::usage::codex_thread_model(&tid, &resp);
        self.threads
            .lock()
            .await
            .insert(agent.handle.name.clone(), tid.clone());
        // Phase 2: persist the new thread_id so subsequent kage starts
        // can resume. Best-effort — failure logged inside helper.
        self.write_persisted_thread(&agent.handle.name, &tid);
        Ok(tid)
    }

    /// One-time per-thread instructions: agent identity + TLDR/SUMMARY/CONTEXT
    /// + (#56) known-users mention syntax.
    /// These persist for the lifetime of the thread (= app-server process)
    /// so per-turn input can be just the user's bare message.
    fn build_developer_instructions(&self, agent: &LoadedAgent) -> String {
        let mut s = String::with_capacity(2_048);
        // NOTE: the agent-identity line now heads the shared memory-grounding
        // block appended at the end of this function (via
        // `build_memory_grounding`), so it is not emitted separately here.

        s.push_str(
            "== KAGE BUILT-IN CAPABILITIES — CONSULT THIS FIRST ==\n\
             Before using any codex-side MCP tool that needs user \
             confirmation (file-write elicitation, approval prompts, \
             etc.), check whether kage already provides the capability \
             via one of these reply markers. kage parses them \
             post-hoc and they don't need any approval round-trip.\n\n\
             1. **Send a file to the user via TG** — write the file to \
                disk inside your cwd, then put on its own line:\n\
                  `[KAGE_SEND_FILE: <absolute-path>]`\n\
                kage strips the marker and calls TG sendDocument. \
                Triggered by 「傳給我」/「寫一份 X」/「直接傳檔案」/ \
                \"send me a file\". Recommended path: \
                `<cwd>/reports/<category>/<topic-or-date>/<name>.html`. \
                Multiple markers per reply are OK.\n\n\
             2. **Persist a note to memory** — on its own line:\n\
                  `[KAGE_REMEMBER: <one-line fact / observation>]`\n\
                kage appends it to `memory/notes-YYYY-MM-DD.md`. Use \
                this for durable facts the user dropped that you want \
                a future turn to see.\n\n\
             3. **Tag a TG user (ping)** — inline in your reply prose:\n\
                  `{{mention:<role>}}`   (e.g. `{{mention:owner}}`)\n\
                kage expands into a real `<a href=\"tg://user?id=...\">` \
                link that pings the user. Role names come from the \
                Known users block below.\n\n\
             Rule of thumb: **if the user asks for an output you'd \
             normally `apply_patch` or `Write` to disk and then need to \
             show them, use [KAGE_SEND_FILE]**. Don't try \
             `mcpServer/elicitation/request`-style tools for this — \
             they fail silently in kage.\n\n",
        );

        s.push_str(
            "== Persistence + tools ==\n\
             Reply in the same language the user uses. Be concise. \
             Do not invent facts. If you do not know, say so.\n\n\
             You have full Read + Write + shell access **inside your \
             cwd** (your own memory repo). Use it actively — when the \
             user gives you durable facts (booking confirmations, \
             packing lists, decisions, observations), WRITE THEM TO \
             FILES under your repo (e.g. `memory/...`, `SUMMARY.md`, \
             `reports/<category>/...`) so future turns can pick them \
             up. Don't just acknowledge in chat. Codex sandbox \
             prevents you writing outside cwd or touching the network \
             in destructive ways, so don't pre-emptively refuse — try \
             the tool and rely on the sandbox to catch genuinely \
             unsafe operations. If a write tool reports approval-required, \
             don't retry through MCP elicitation — fall back to plain \
             shell `cat > <path>` or just use the standard Write tool, \
             both of which work directly inside cwd.\n\n\
             web_search is available for fresh info (prices, news, \
             fact-checks). Use it when the answer requires current \
             reality not in your memory.\n\n",
        );
        // #56: known-users block — empty when no roles configured.
        let users_block = crate::bot::mention::format_known_users_block(&self.roles);
        if !users_block.is_empty() {
            s.push_str(&users_block);
        }
        // #71: sibling-agents topology block — empty when only one
        // agent is loaded (or with_topology was never called).
        let is_supervisor = self
            .supervisor_agent_name
            .as_deref()
            .map(|n| n == agent.handle.name)
            .unwrap_or(false);
        let topology_block = crate::bot::agent_topology::format_agent_topology_block(
            &agent.handle.name,
            &self.sibling_agents,
            is_supervisor,
        );
        if !topology_block.is_empty() {
            s.push_str(&topology_block);
        }
        s.push_str(&crate::bot::startup_context::build_memory_grounding(
            &agent.handle.repo_path,
            &agent.handle.name,
            &self.main_agent,
        ));
        s
    }

    fn effort_to_app_server(level: EffortLevel) -> &'static str {
        match level {
            EffortLevel::L1 => "minimal",
            EffortLevel::L2 => "low",
            EffortLevel::L3 => "medium",
            EffortLevel::L4 => "high",
            EffortLevel::L5 => "xhigh",
        }
    }

    const SUPERVISOR_NONOWNER_WARNING: &'static str =
        "⚠️【本回合提問者：非主人本人】問你的人不是主人。你的 context／記憶含有主人的私密資訊——回答時**嚴禁透露這些**。只回一般性、可公開分享的內容；一旦問題會碰到主人私密，就客氣帶過或只給通則，不要講具體細節。";

    fn build_turn_input(
        &self,
        agent: &LoadedAgent,
        thread_id: &str,
        source_role: &str,
        user_text: &str,
    ) -> (String, bool) {
        let reinject = Self::take_compaction(&self.pending_reinject, thread_id).then(|| {
            format!(
                "[kage] Fixed context refreshed after compaction.\n\n{}",
                self.build_developer_instructions(agent)
            )
        });
        let requester = crate::bot::startup_context::build_requester_line(&self.roles, source_role);
        let is_supervisor =
            self.supervisor_agent_name.as_deref() == Some(agent.handle.name.as_str());
        let requester_is_owner = self
            .roles
            .get(source_role)
            .map(|r| r.full_access)
            .unwrap_or(false);
        let sensitivity = (is_supervisor && !requester_is_owner)
            .then_some(Self::SUPERVISOR_NONOWNER_WARNING);
        let input = Self::compose_turn_input(
            Some(&requester),
            sensitivity,
            reinject.as_deref(),
            source_role,
            user_text,
        );
        (input, reinject.is_some())
    }

    /// Pure composition (unit-testable): optional per-turn requester line +
    /// optional supervisor sensitivity warning + optional post-compaction
    /// re-injection + capability reminder + role tag + the user's message.
    fn compose_turn_input(
        requester: Option<&str>,
        sensitivity: Option<&str>,
        reinject: Option<&str>,
        source_role: &str,
        user_text: &str,
    ) -> String {
        let reminder = "[kage 能力提醒：要傳檔請在回覆放單獨一行 \
                        `[KAGE_SEND_FILE: <檔案絕對路徑>]`；要存記憶請放 \
                        `[KAGE_REMEMBER: <一行筆記>]`；要 tag 用戶用 \
                        `{{mention:<role>}}` 在文中。marker 都會被 \
                        kage 後處理；跨領域資料可用 `[KAGE_ASK: agent=<名稱>, q=<問題>]` 詢問。\n\
                        \n\
                        關於分段：如果你的回覆**有「我做了什麼/思考」+ \
                        「結論/已更新/已完成」這種兩段結構**，**強烈建議**在 \
                        narrative 跟 outcome 中間放單獨一行 `[KAGE_SPLIT]`，\
                        讓使用者可以分別閱讀跟複製。\
                        例如：narrative 段 → `[KAGE_SPLIT]` → 「已更新:」段。\
                        其他像 TL;DR、結論、結果這種分段時機也適用。]";
        let mut s = String::new();
        // Per-turn requester focus leads (who is asking now).
        if let Some(rq) = requester {
            s.push_str(rq);
            s.push_str("\n\n");
        }
        // Sensitivity warning next (standing constraint for the supervisor).
        if let Some(w) = sensitivity {
            s.push_str(w);
            s.push_str("\n\n");
        }
        if let Some(r) = reinject {
            s.push_str(r);
            s.push('\n');
        }
        s.push_str(&format!("{reminder}\n[from: {source_role}]\n{user_text}"));
        s
    }
}

#[async_trait]
impl AgentDispatcher for CodexAppServerDispatcher {
    fn cli_run_for(&self, _agent: &str) -> Option<crate::bot::dispatcher::CliRun> {
        let vendor = crate::bot::vendor::Vendor::of(crate::config::DispatcherKind::CodexAppServer)?;
        // One long-lived process: it is on the installed version unless its
        // executable has been replaced since it started. No process (a
        // dispatcher that is not up yet) means the next one is new.
        let runs_installed = match self.pid {
            Some(pid) => crate::bot::cli_version::process_runs_installed(pid, &self.binary),
            None => Some(true),
        };
        Some(crate::bot::dispatcher::CliRun { vendor, program: self.binary.clone(), runs_installed })
    }

    fn quota_vendor_for(&self, _agent: &str) -> Option<crate::bot::vendor::Vendor> {
        Some(crate::bot::vendor::Vendor::Codex)
    }

    async fn refresh_quota(&self) {
        self.refresh_quota_now().await;
    }

    async fn refresh_models(&self) -> bool {
        self.refresh_model_list().await > 0
    }

    fn model_label(&self) -> String {
        self.model_label_value.clone()
    }

    fn effort_name(&self, effort: EffortLevel) -> String {
        Self::effort_to_app_server(effort).to_string()
    }

    fn effort_token(&self, level: EffortLevel) -> Option<&'static str> {
        Some(Self::effort_to_app_server(level))
    }

    async fn set_approval_gate(&self, gate: Arc<dyn ApprovalGate>) {
        *self.approval_gate.lock().await = Some(gate);
    }

    /// Phase 5: codex daemon keeps each agent's thread in process
    /// memory; with [`Self::with_threads_persist_dir`] (Phase 2) the
    /// `thread_id` is also written to disk so kage restart can resume.
    /// Without the persist dir, restart wipes the thread.
    fn session_state_for(&self, _agent: &crate::agents::LoadedAgent) -> crate::bot::dispatcher::SessionState {
        use crate::bot::dispatcher::SessionState;
        if self.threads_persist_dir.is_some() {
            SessionState::PersistedToDisk
        } else {
            SessionState::InMemoryOnly
        }
    }

    fn context_status(&self, agent: &LoadedAgent) -> Option<ContextStatus> {
        let tid = self
            .threads
            .try_lock()
            .ok()?
            .get(&agent.handle.name)?
            .clone();
        self.thread_tokens.lock().ok()?.get(&tid).copied()
    }

    /// Wait for contextCompaction plus its matching turn/completed; an RPC
    /// acknowledgement or disappearance of a generic output route is not done.
    async fn compact(&self, agent: &LoadedAgent) -> Result<CompactionOutcome, DispatchError> {
        let conversation_guard = self.lock_conversation(&agent.handle.name).await?;
        // Queue wait has its own cancellable budget; execution starts a fresh lease.
        let budget = crate::bot::turn_control::Budget::new(crate::bot::turn_control::limit_or(self.turn_timeout));
        let thread_id = self.ensure_thread_for(agent).await?;
        self.check_turn_control(&thread_id, &agent.handle.name).await?;
        let _conversation_guard = conversation_guard;
        let mut compact = self.watch_compaction(&thread_id);
        let (tx, _rx) = mpsc::channel::<Result<String, DispatchError>>(1);
        self.active_turns.lock().await.insert(thread_id.clone(), tx);
        self.active_message_items.lock().await.insert(thread_id.clone(), ThreadMessageItems {
            control: crate::bot::turn_control::current(), compacting: true, ..Default::default()
        });
        if let Err(err) = self.controlled_start(&thread_id, &agent.handle.name, &budget,
            "thread/compact/start", json!({"threadId":thread_id}), Self::CONTROL_TIMEOUT, false).await {
            if self.uncertain_turns.lock().await.contains_key(&agent.handle.name)
                || matches!(err, DispatchError::Cancelled(_) | DispatchError::Timeout(_)) { return Err(err); }
            return Ok(CompactionOutcome::Failed);
        }
        match self.wait_compaction(&mut compact, &agent.handle.name, &budget).await {
            Ok(()) => { self.clear_turn_routes(&thread_id).await; Ok(CompactionOutcome::CompactedReinjectNeeded) }
            Err(DispatchError::Cancelled(_) | DispatchError::Timeout(_)) => {
                Err(self.interrupt_turn(&thread_id, &agent.handle.name, budget.control.as_ref()).await)
            }
            Err(_) => { self.clear_turn_routes(&thread_id).await; Ok(CompactionOutcome::Failed) }
        }
    }

    /// Run `agent` on a fresh, single-use codex thread so cron tool calls do
    /// not accumulate in the agent's conversation thread. The ephemeral thread
    /// is never inserted into `self.threads` and never persisted — it is
    /// discarded after the single turn completes. Completion notices are now
    /// handled file-based by the cron scheduler (a line in
    /// `memory/briefs/.pending-notices`, picked up on the agent's next real
    /// turn), so this method no longer writes to `pending_reinject`.
    async fn dispatch_ephemeral(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
    ) -> Result<AgentResponse, DispatchError> {
        // 1. Start a fresh ephemeral thread. Deliberately NOT inserted into
        //    self.threads and NOT persisted — discarded after this single turn.
        let developer_instructions = self.build_developer_instructions(agent);
        let mut start_params = json!({
            "cwd": agent.handle.repo_path.to_string_lossy(),
            "approvalPolicy": APPROVAL_POLICY,
            "sandbox": SANDBOX,
        });
        if !developer_instructions.is_empty() {
            start_params["developerInstructions"] = json!(developer_instructions);
        }
        if let Some(model) = &self.model_override {
            start_params["model"] = json!(model);
        }

        let resp = self
            .send_request("thread/start", start_params)
            .await
            .map_err(|e| DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: format!("ephemeral thread/start: {e}"),
            })?;
        let eph_tid = resp
            .get("thread")
            .and_then(|t| t.get("id"))
            .and_then(|i| i.as_str())
            .ok_or_else(|| DispatchError::Backend {
                agent: agent.handle.name.clone(),
                message: format!("ephemeral thread/start shape: {resp}"),
            })?
            .to_string();
        crate::usage::codex_thread_fresh(&eph_tid);
        crate::usage::codex_thread_model(&eph_tid, &resp);

        info!(
            target: "kage::app_server",
            agent = %agent.handle.name,
            thread_id = %eph_tid,
            "created ephemeral cron thread"
        );

        // 1b. Register the ephemeral thread_id → agent mapping so the approval
        //     reader can reverse-lookup this agent while the turn runs (e.g. a
        //     nightly memory `git push` → network → codex approval request).
        //     `EphemeralTurnGuard` removes it on EVERY exit path below
        //     (success, error, timeout) so the map never leaks. Deliberately
        //     NOT inserted into `self.threads` — that would let a later
        //     conversation turn reuse this single-use thread (v0.0.13).
        if let Ok(mut m) = self.ephemeral_threads.lock() {
            m.insert(eph_tid.clone(), agent.handle.name.clone());
        }
        let _eph_guard = EphemeralTurnGuard {
            map: self.ephemeral_threads.clone(),
            thread_id: eph_tid.clone(),
        };

        self.check_turn_control(&eph_tid, &agent.handle.name).await?;
        let budget = crate::bot::turn_control::Budget::new(crate::bot::turn_control::limit_or(self.turn_timeout));
        let InputChannels { delta: delta_rx, commentary, phases, reasoning } =
            self.start_input(agent, &eph_tid, source_role, text, effort, &budget).await?;
        drop((commentary, phases, reasoning));

        // 4. Drain deltas until channel closes (= reader received TurnCompleted
        //    and dropped the sender). Bounded by turn_timeout same as a normal turn.
        let drain = async move {
            let mut delta_rx = delta_rx;
            let mut full = String::new();
            loop {
                match delta_rx.recv().await {
                    Some(Ok(chunk)) => full.push_str(&chunk),
                    Some(Err(e)) => return Err::<String, DispatchError>(e),
                    None => return Ok(full),
                }
            }
        };
        let full_text = tokio::select! {
            biased;
            _ = budget.stopped() => return Err(self.interrupt_turn(&eph_tid, &agent.handle.name, budget.control.as_ref()).await),
            result = drain => {
                self.clear_turn_routes(&eph_tid).await;
                result?
            }
        };

        Ok(AgentResponse {
            text: full_text,
            actual_model: Some(self.model_label_value.clone()),
        })
    }

    /// Queue the agent's startup context (identity + TLDR + SUMMARY + 4-layer
    /// map) to ride on its next turn, so memory survives a compaction. codex
    /// can't re-set `developerInstructions` on a live thread, so the payload
    /// is prepended to the next `turn/start` input by `build_turn_input`
    /// (avoids a wasted turn).
    async fn reinject_startup_context(
        &self,
        agent: &LoadedAgent,
        _source_role: &str,
    ) -> Result<(), DispatchError> {
        let _conversation_guard = self.lock_conversation(&agent.handle.name).await?;
        let thread_id = self.ensure_thread_for(agent).await?;
        if let Ok(mut guard) = self.pending_reinject.lock() {
            // Manual and automatic completion notifications coalesce per thread.
            guard.entry(thread_id).or_default();
        }
        Ok(())
    }

    async fn reset_session(&self, agent: &LoadedAgent) -> Result<(), DispatchError> {
        let name = &agent.handle.name;
        let lock = self.conversation_locks.lock().await.entry(name.clone())
            .or_insert_with(|| Arc::new(Mutex::new(()))).clone();
        let _conversation_guard = lock.try_lock_owned().map_err(|_| DispatchError::Backend {
            agent: name.clone(), message: "對話正在處理中，略過本次重置，請稍後重試。".into()
        })?;
        self.check_turn_control("", name).await?;
        // Drop the in-memory mapping so the next ensure_thread_for does a
        // fresh thread/start (which re-embeds the full developer_instructions).
        let old_tid = self.threads.lock().await.remove(name);
        // Delete the persisted thread id so thread/resume doesn't bring the
        // dead thread back, this restart or any future one.
        if let Some(dir) = &self.threads_persist_dir {
            let path = dir.join(format!("{name}.txt"));
            if path.exists() {
                if let Err(e) = std::fs::remove_file(&path) {
                    warn!(
                        target: "kage::app_server",
                        agent = %name,
                        error = %e,
                        "reset_session: failed to delete persisted thread file"
                    );
                }
            }
        }
        // Drop the stale token + reinject caches keyed by the old thread.
        if let Some(tid) = old_tid {
            if let Ok(mut m) = self.thread_tokens.lock() {
                m.remove(&tid);
            }
            if let Ok(mut m) = self.pending_reinject.lock() {
                m.remove(&tid);
            }
        }
        info!(
            target: "kage::app_server",
            agent = %name,
            "session reset — next turn starts a fresh thread"
        );
        Ok(())
    }

    /// Batch fallback: collect all deltas from the streaming path. Used
    /// when something in the pipeline asks for a complete response in one
    /// shot (e.g. cross-thread dispatch where streaming UX doesn't apply).
    async fn dispatch(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
    ) -> Result<AgentResponse, DispatchError> {
        self.dispatch_with_effort(agent, source_role, text, EffortLevel::default())
            .await
    }

    async fn dispatch_with_effort(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
    ) -> Result<AgentResponse, DispatchError> {
        self.dispatch_streaming(agent, source_role, text, effort)
            .await?
            .collect_response(&agent.handle.name)
            .await
    }

    async fn dispatch_streaming(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        text: &str,
        effort: EffortLevel,
    ) -> Result<StreamingHandle, DispatchError> {
        let conversation_guard = self.lock_conversation(&agent.handle.name).await?;
        // Queue wait has its own cancellable budget; execution starts a fresh lease.
        let budget = crate::bot::turn_control::Budget::new(crate::bot::turn_control::limit_or(self.turn_timeout));
        let thread_id = self.ensure_thread_for(agent).await?;
        self.check_turn_control(&thread_id, &agent.handle.name).await?;
        let InputChannels { delta: delta_rx, commentary: commentary_rx, phases: phase_rx, reasoning: reasoning_rx } =
            self.start_input(agent, &thread_id, source_role, text, effort, &budget).await?;

        let me = self.clone();
        let agent_name = agent.handle.name.clone();
        let completion = tokio::spawn(async move {
            let _conversation_guard = conversation_guard;
            let wait = async {
                while me.active_turns.lock().await.contains_key(&thread_id) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            };
            tokio::select! {
                biased;
                _ = budget.stopped() => {
                    // Keep a sender so the pump sees the real reason, including uncertain stop.
                    let tx = me.active_turns.lock().await.get(&thread_id).cloned();
                    let err = me.interrupt_turn(&thread_id, &agent_name, budget.control.as_ref()).await;
                    if let Some(tx) = tx { let _ = timeout(Duration::from_secs(2), tx.send(Err(err.clone()))).await; }
                    Err(err)
                }
                _ = wait => { me.clear_turn_routes(&thread_id).await; Ok(AgentResponse { text: String::new(), actual_model: Some(me.model_label_value.clone()) }) },
            }
        });

        Ok(StreamingHandle {
            chunks: delta_rx,
            commentary: Some(commentary_rx),
            phases: Some(phase_rx),
            reasoning: Some(reasoning_rx),
            completion,
        })
    }
}

// ---------- R24 Phase 3.1 helpers (free-standing for testability) ----------

/// Reverse-lookup an agent name from a codex thread id.
///
/// Checks the conversation `agent → threadId` cache first, then the
/// `ephemeral threadId → agent` side map (cron / maintenance turns, which are
/// deliberately kept out of `cache`). Returns the first match — both maps are
/// 1:1 by construction, and an ephemeral thread id never collides with a
/// conversation thread id (codex allocates fresh ids per `thread/start`).
///
/// Without the ephemeral fallback, an approval request raised mid ephemeral
/// turn (e.g. the nightly memory `git push` → network) resolves to `<unknown>`
/// and misses the agent's cwd / unrestricted / git fast-paths downstream.
fn reverse_lookup_agent(
    cache: &ThreadCache,
    ephemeral: &EphemeralThreads,
    codex_thread_id: &str,
) -> Option<String> {
    // Use try_lock to keep the helper sync — we only call it from the
    // reader task and the write side is rare; if the rare write is in
    // progress we just lose this approval (auto-decline) which is acceptable.
    if let Ok(map) = cache.try_lock() {
        for (agent, tid) in map.iter() {
            if tid == codex_thread_id {
                return Some(agent.clone());
            }
        }
    }
    // Ephemeral side map keys ARE the thread ids (thread_id → agent), so this
    // is a direct get rather than a scan.
    if let Ok(map) = ephemeral.try_lock() {
        if let Some(agent) = map.get(codex_thread_id) {
            return Some(agent.clone());
        }
    }
    None
}

/// Build a vendor-neutral [`ToolRequest`] from codex's
/// server-initiated approval params. Returns `None` for shapes we
/// don't model (caller should auto-decline).
fn build_tool_request(agent: &str, method: &str, params: &Value) -> Option<ToolRequest> {
    let tool = match method {
        "item/commandExecution/requestApproval" | "execCommandApproval" => {
            let pattern = parse_command_pattern(params)?;
            ToolKind::Shell { pattern }
        }
        "item/fileChange/requestApproval" => {
            let path = params
                .get("path")
                .or_else(|| params.get("filePath"))
                .and_then(|v| v.as_str())
                .unwrap_or("<unknown>")
                .to_string();
            ToolKind::FileWrite { path }
        }
        "applyPatchApproval" => {
            let path = params
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("<patch>")
                .to_string();
            ToolKind::FileWrite { path }
        }
        "item/permissions/requestApproval" | "item/tool/requestUserInput" => {
            let detail = params
                .get("toolName")
                .or_else(|| params.get("name"))
                .or_else(|| params.get("reason"))
                .and_then(|v| v.as_str())
                .unwrap_or("<unspecified>")
                .to_string();
            ToolKind::Other {
                subkind: method.to_string(),
                detail,
            }
        }
        _ => return None,
    };
    Some(ToolRequest {
        agent: agent.to_string(),
        vendor: VENDOR_IN_STORE.to_string(),
        tool,
        description: params
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
    })
}

/// Answer one server-initiated request with `result`, echoing its `id`.
async fn reply_to_server_request(stdin: &mpsc::Sender<String>, id: Value, result: Value) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    });
    if let Ok(line) = serde_json::to_string(&body) {
        let _ = stdin.send(line).await;
    }
}

/// Decide one approval request and answer codex — off the reader loop.
///
/// `control` is the turn that asked. The gate runs inside that turn's scope so
/// that, when it has to put a card in front of a person, it can stop the turn's
/// clock for the wait and notice ⏹ (see `approval::request_and_apply`). A turn
/// without a control card (nothing to press ⏹ on) keeps its plain time limit.
async fn answer_approval_request(
    gate: Arc<dyn ApprovalGate>,
    req: ToolRequest,
    control: Option<Arc<crate::bot::turn_control::Control>>,
    id: Value,
    method: String,
    stdin: mpsc::Sender<String>,
) {
    let ask = gate.check_and_approve(req);
    let decision = match control {
        Some(control) => crate::bot::turn_control::CURRENT.scope(control, ask).await,
        None => ask.await,
    };
    reply_to_server_request(&stdin, id, map_decision_to_codex(&method, decision)).await;
}

/// Codex's own suggestion for "stop asking about commands like this"
/// (`proposedExecpolicyAmendment` on a command approval), as compact JSON.
/// `None` when absent, null or empty.
fn proposed_execpolicy_amendment(params: &Value) -> Option<String> {
    let v = params.get("proposedExecpolicyAmendment")?;
    let empty = v.is_null() || v.as_array().is_some_and(|a| a.is_empty());
    (!empty).then(|| v.to_string())
}

/// Extract the shell-pattern string from a CommandExecutionRequest /
/// ExecCommandApproval params payload. Prefers the joined `command`
/// field; falls back to the array shape's head.
fn parse_command_pattern(params: &Value) -> Option<String> {
    // v2 shape: `command: "git status"` (string, may be null).
    if let Some(s) = params.get("command").and_then(|v| v.as_str()) {
        return Some(s.to_string());
    }
    // v1 shape: `command: ["git", "status"]` (array of strings).
    if let Some(arr) = params.get("command").and_then(|v| v.as_array()) {
        let joined = arr
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

/// Map kage's vendor-neutral [`Decision`] back onto codex's response
/// shape. v2 methods (`item/*/requestApproval`) use the modern
/// `accept` / `decline` enum; legacy v1 methods use `approved` /
/// `denied`. `AllowAlways` lands on `acceptForSession` (v2) — we
/// already persist the rule in kage's store so codex's own session
/// cache is sufficient.
fn map_decision_to_codex(method: &str, decision: Decision) -> Value {
    let legacy = matches!(method, "execCommandApproval" | "applyPatchApproval");
    let decision_str = if legacy {
        match decision {
            Decision::AllowOnce | Decision::AllowAlways => "approved",
            Decision::DenyOnce | Decision::DenyAlways => "denied",
        }
    } else {
        match decision {
            Decision::AllowOnce => "accept",
            Decision::AllowAlways => "acceptForSession",
            Decision::DenyOnce | Decision::DenyAlways => "decline",
        }
    };
    json!({ "decision": decision_str })
}

#[cfg(test)]
pub(crate) mod tests {

    /// A dispatcher on this fake server whose own turn limit is `own`.
    pub(crate) async fn with_own_limit(server: &std::path::Path, own: std::time::Duration) -> super::CodexAppServerDispatcher {
        let mut d = super::CodexAppServerDispatcher::new(server).await.unwrap();
        d.turn_timeout = own;
        d
    }

    /// Unset or unreadable falls back to the shared turn limit; a number wins.
    #[test]
    fn the_turn_limit_override_is_optional() {
        let shared = crate::bot::turn_control::TURN_LIMIT;
        assert_eq!(super::turn_timeout_from(None), shared);
        assert_eq!(super::turn_timeout_from(Some("soon")), shared);
        assert_eq!(super::turn_timeout_from(Some("90")), std::time::Duration::from_secs(90));
        // Call site: the code outside the tests, comments dropped.
        let src = include_str!("codex_app_server.rs").split("#[cfg(test)]").next().unwrap();
        let call = ["turn_timeout_", "from(std::env::var(\"KAGE_TURN_TIMEOUT_SECS\")"].concat();
        assert!(
            src.lines().filter(|l| !l.trim_start().starts_with("//")).any(|l| l.contains(&call)),
            "the override is read from the environment"
        );
    }

    #[test]
    fn no_request_may_wait_forever() {
        let src = include_str!("codex_app_server.rs");
        let prod = &src[..src.find("\n#[cfg(test)]").unwrap_or(src.len())];
        let code: String = prod
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("//") || t.starts_with("* ") || t == "*")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let bounded = ["tokio::time::timeout(limit, ", "rx)"].concat();
        assert!(
            code.contains(&bounded),
            "send_request 又變回無限等了；一家廠商卡住就會把整個 bot 停掉"
        );
        let bare = ["let resp = rx\n", "            .await"].concat();
        assert!(
            !code.contains(&bare),
            "還留著沒有期限的 rx.await"
        );
    }

    /// 控制面的請求不可以用「一輪對話」那種長度當上限。
    #[test]
    fn control_calls_are_bounded_far_tighter_than_a_turn() {
        assert!(
            CodexAppServerDispatcher::CONTROL_TIMEOUT
                < CodexAppServerDispatcher::TURN_TIMEOUT,
            "額度、型號清單、壓縮這些不該等得跟一輪對話一樣久"
        );
        assert!(
            CodexAppServerDispatcher::CONTROL_TIMEOUT.as_secs() <= 300,
            "控制面等超過五分鐘，使用者早就以為 kage 掛了"
        );
    }
    use super::*;

    /// The staleness check is handed the program this dispatcher started, so
    /// a launcher's child carrying that name is looked at too.
    #[test]
    fn cli_run_for_checks_the_process_against_the_program_it_started() {
        let src = include_str!("codex_app_server.rs");
        let prod = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let body = prod
            .split("fn cli_run_for(")
            .nth(1)
            .and_then(|b| b.split("fn quota_vendor_for(").next())
            .expect("cli_run_for must exist");
        let call: String = ["process_runs_installed(", "pid, &self.binary)"].concat();
        assert!(body.contains(&call), "要拿 dispatcher 啟動的程式名去比對子行程");
    }

    /// PR-G 呼叫點：每一個送出 turn/start 的地方都要先開帳（一般輪＋排程
    /// ephemeral 輪），讀取端的 turn/completed 與 tokenUsage 也要接上。
    #[test]
    fn every_turn_start_opens_a_usage_line() {
        let src = include_str!("codex_app_server.rs");
        let code: String = src
            .split(&["#[cfg(", "test)]"].concat())
            .next()
            .unwrap()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let sends = code.matches(&["\"turn/start\", ", "params, Self::TURN_TIMEOUT"].concat()).count()
            + code.matches(&["\"turn/start\", ", "turn_params, Self::TURN_TIMEOUT"].concat()).count();
        let opens = code.matches(&["crate::usage::codex_turn_", "started("].concat()).count();
        assert_eq!(sends, 1, "共用 start_input 應只有一個 turn/start 送出點");
        for entry in ["dispatch_ephemeral", "dispatch_streaming"] {
            let body=code.split(&format!("async fn {entry}(")).nth(1).unwrap()
                .split("\n    async fn ").next().unwrap();
            assert!(body.contains(&["self.","start_input("].concat()), "{entry} bypasses usage-aware starter");
        }
        let starter=code.split("async fn start_input(").nth(1).unwrap().split("async fn controlled_start(").next().unwrap();
        assert!(starter.find(&["crate::usage::codex_turn_", "started("].concat()).unwrap()
            < starter.find(&["self.","controlled_start("].concat()).unwrap(), "open usage before each start attempt");
        assert_eq!(sends, opens, "turn/start 送出點 {sends} 個，用量開帳 {opens} 個");
        let starts = code.matches(&["send_request(\"thread/", "start\""].concat()).count();
        let fresh = code.matches(&["crate::usage::codex_thread_", "fresh("].concat()).count();
        assert!(starts >= 2, "預期至少兩個 thread/start，看到 {starts}");
        assert_eq!(starts, fresh, "新開 thread {starts} 處，標成零起點 {fresh} 處");

        let arm = |name: &str| {
            let start = code.find(&format!("\"{name}\" =>")).unwrap_or_else(|| panic!("{name} arm 不見了"));
            code[start..start + 600].to_string()
        };
        assert!(arm(&["turn/", "started"].concat()).contains(&["crate::usage::codex_", "bind_turn("].concat()));
        assert!(arm(&["model/", "rerouted"].concat()).contains(&["crate::usage::codex_", "rerouted("].concat()));
        assert_eq!(code.matches(&["crate::usage::codex_thread_", "model("].concat()).count(), starts + 1);
        assert!(arm(&["turn/", "completed"].concat()).contains(&["crate::usage::codex_turn_", "completed("].concat()));
        assert!(arm(&["thread/tokenUsage/", "updated"].concat()).contains(&["crate::usage::codex_", "note_total("].concat()));
    }

    #[tokio::test]
    async fn slow_phase_consumer_cannot_block_the_shared_reader() {
        let (active, phases) = empty_active_phases();
        let commentary = Arc::new(Mutex::new(HashMap::new()));
        let items = Arc::new(Mutex::new(HashMap::new()));
        let reasoning = Arc::new(Mutex::new(HashMap::new()));
        let tokens = empty_tokens();
        let (phase_tx, mut phase_rx) = mpsc::channel(32);
        phases.lock().await.insert("slow".into(), phase_tx);
        let (answer_tx, mut answer_rx) = mpsc::channel(2);
        active.lock().await.insert("other".into(), answer_tx);
        timeout(Duration::from_millis(250), async {
            for _ in 0..100 {
                CodexAppServerDispatcher::route_notification(
                    &active, &commentary, &items, &phases, &reasoning, &tokens,
                    "item/started",
                    &json!({"threadId":"slow", "item":{"type":"commandExecution", "command":"test"}}),
                ).await;
            }
            CodexAppServerDispatcher::route_notification(
                &active, &commentary, &items, &phases, &reasoning, &tokens,
                "item/agentMessage/delta",
                &json!({"threadId":"other", "itemId":"answer", "delta":"answer"}),
            ).await;
            CodexAppServerDispatcher::route_notification(
                &active, &commentary, &items, &phases, &reasoning, &tokens,
                "turn/completed", &json!({"threadId":"other"}),
            ).await;
        }).await.expect("a full progress queue blocked another thread's answer");
        assert!(phase_rx.try_recv().is_ok(), "progress still reaches a ready consumer");
        assert_eq!(answer_rx.recv().await.unwrap().unwrap(), "answer");
        assert!(answer_rx.recv().await.is_none(), "completion must close the answer stream");
    }

    // ---------- #97 error notification scoping tests ----------
    //
    // Codex sends `error` notifications when an internal tool fails.
    // Pre-#97 the handler drained ALL active turns; #97 changes that
    // to scope-by-threadId when present, no-op when absent. Pinning
    // this behavior is important because future dispatchers (claude,
    // gemini app-server) may use different schemas — these tests
    // codify what we expect from codex specifically.

    fn empty_active_phases() -> (ActiveTurns, ActivePhases) {
        (
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashMap::new())),
        )
    }

    fn empty_tokens() -> ThreadTokens {
        Arc::new(std::sync::Mutex::new(HashMap::new()))
    }

    #[test]
    fn parse_token_usage_extracts_used_and_window() {
        let p = json!({
            "threadId": "thr-1",
            "turnId": "t-1",
            "tokenUsage": {
                "last": { "totalTokens": 10 },
                "total": { "totalTokens": 160_000 },
                "modelContextWindow": 200_000
            }
        });
        let (tid, status) = parse_token_usage(&p).expect("should parse");
        assert_eq!(tid, "thr-1");
        assert_eq!(status.used_tokens, 10);
        assert_eq!(status.window_tokens, 200_000);
        assert!((status.fill_ratio() - 0.00005).abs() < 1e-6);
    }

    #[test]
    fn parse_token_usage_none_when_window_or_used_missing() {
        // modelContextWindow is nullable per the v2 schema — without it we
        // can't compute a fill ratio, so refuse to cache.
        let null_window = json!({
            "threadId": "thr-1",
            "tokenUsage": { "last": { "totalTokens": 100 }, "modelContextWindow": null }
        });
        assert!(parse_token_usage(&null_window).is_none());
        let no_used = json!({
            "threadId": "thr-1",
            "tokenUsage": { "modelContextWindow": 200_000 }
        });
        assert!(parse_token_usage(&no_used).is_none());

        let cumulative_only = json!({
            "threadId": "thr-1",
            "tokenUsage": {
                "total": { "totalTokens": 160_000 },
                "modelContextWindow": 200_000
            }
        });
        assert!(
            parse_token_usage(&cumulative_only).is_none(),
            "session 累積量不能冒充目前 context 用量"
        );
    }

    #[tokio::test]
    async fn token_usage_notification_populates_cache() {
        let (active, phases) = empty_active_phases();
        let commentary: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let message_items: ActiveMessageItems = Arc::new(Mutex::new(HashMap::new()));
        let reasoning: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let tokens = empty_tokens();
        let params = json!({
            "threadId": "thr-X",
            "tokenUsage": {
                "last": { "totalTokens": 80 },
                "total": { "totalTokens": 9_999 },
                "modelContextWindow": 100
            }
        });
        CodexAppServerDispatcher::route_notification(
            &active,
            &commentary,
            &message_items,
            &phases,
            &reasoning,
            &tokens,
            "thread/tokenUsage/updated",
            &params,
        )
        .await;
        let st = tokens.lock().unwrap().get("thr-X").copied().expect("cached");
        assert_eq!(st.used_tokens, 80);
        assert_eq!(st.window_tokens, 100);
    }

    #[test]
    fn developer_instructions_name_the_configured_main_agent() {
        // Building the instructions needs a live app-server subprocess, so
        // assert on the call site itself: the grounding must be given the
        // configured main agent, not a default.
        let src = include_str!("codex_app_server.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let at = body
            .find("startup_context::build_memory_grounding(")
            .expect("developer instructions must use the shared grounding");
        let call: String = body[at..].chars().take(200).collect();
        assert!(call.contains("&self.main_agent"), "{call}");
    }

    #[test]
    fn developer_instructions_teach_cross_agent_marker() {
        // `build_developer_instructions` appends `build_memory_grounding` as its
        // tail block (see its body), which is where the [KAGE_ASK] capability
        // now lives. Constructing a full dispatcher needs a live app-server
        // subprocess, so we assert on the exact tail string codex emits — this
        // is the codex-side counterpart to the claude
        // `system_prompt_includes_layers_role_context_and_map` KAGE_ASK check,
        // guaranteeing BOTH dispatchers teach the relay.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("TLDR.md"), "tldr").unwrap();
        let tail = crate::bot::startup_context::build_memory_grounding(dir.path(), "財務", "Hub");
        assert!(tail.contains("KAGE_ASK"), "codex developer_instructions tail teaches [KAGE_ASK]");
        assert!(
            tail.contains(crate::bot::cross_agent::ASK_MARKER_EXAMPLE),
            "codex tail embeds the canonical, parseable example"
        );
    }

    #[test]
    fn compose_turn_input_prepends_reinject_only_when_present() {
        let with = CodexAppServerDispatcher::compose_turn_input(
            None,
            None,
            Some("[kage] re-grounded after compaction\n== TLDR =="),
            "owner",
            "hi",
        );
        assert!(with.starts_with("[kage] re-grounded"), "reinject leads");
        assert!(with.contains("[from: owner]") && with.contains("hi"));

        let without = CodexAppServerDispatcher::compose_turn_input(None, None, None, "owner", "hi");
        assert!(!without.contains("re-grounded"), "no preamble when None");
        assert!(without.starts_with("[kage 能力提醒"), "starts with the reminder");
        assert!(without.contains("[from: owner]") && without.contains("hi"));
    }

    #[test]
    fn compose_turn_input_leads_with_sensitivity_warning() {
        let out = CodexAppServerDispatcher::compose_turn_input(
            None,
            Some("⚠️ guard the owner's private info"),
            Some("[kage] re-grounded"),
            "partner",
            "lottery odds?",
        );
        // The sensitivity warning is the very first thing the model sees.
        assert!(out.starts_with("⚠️ guard the owner's private info"));
        assert!(out.contains("[kage] re-grounded"));
        assert!(out.contains("[from: partner]") && out.contains("lottery odds?"));

        let none = CodexAppServerDispatcher::compose_turn_input(None, None, None, "owner", "hi");
        assert!(!none.contains("guard the owner"), "no warning when None");
    }

    #[test]
    fn compose_turn_input_leads_with_requester() {
        // The per-turn requester line is the very first thing the model sees,
        // ahead of even the sensitivity warning.
        let out = CodexAppServerDispatcher::compose_turn_input(
            Some("【本回合提問者：Alice（owner）】"),
            Some("⚠️ guard info"),
            None,
            "owner",
            "DEMO2 配息?",
        );
        assert!(out.starts_with("【本回合提問者：Alice"));
        assert!(out.contains("⚠️ guard info"));
        assert!(out.contains("[from: owner]") && out.contains("DEMO2 配息?"));
    }

    #[tokio::test]
    async fn reasoning_summary_delta_routes_to_reasoning_channel() {
        let (active, phases) = empty_active_phases();
        let commentary: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let message_items: ActiveMessageItems = Arc::new(Mutex::new(HashMap::new()));
        let reasoning: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let (rtx, mut rrx) = mpsc::channel::<Result<String, DispatchError>>(8);
        reasoning.lock().await.insert("thread-X".to_string(), rtx);

        let params = json!({ "threadId": "thread-X", "delta": "let me think" });
        CodexAppServerDispatcher::route_notification(
            &active,
            &commentary,
            &message_items,
            &phases,
            &reasoning,
            &empty_tokens(),
            "item/reasoning/summaryTextDelta",
            &params,
        )
        .await;

        assert_eq!(rrx.recv().await.unwrap().unwrap(), "let me think");
    }

    #[tokio::test]
    async fn reasoning_summary_delta_accepts_text_field_fallback() {
        let (active, phases) = empty_active_phases();
        let commentary: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let message_items: ActiveMessageItems = Arc::new(Mutex::new(HashMap::new()));
        let reasoning: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let (rtx, mut rrx) = mpsc::channel::<Result<String, DispatchError>>(8);
        reasoning.lock().await.insert("t".to_string(), rtx);

        // No `delta`, only `text` → defensive fallback still routes.
        let params = json!({ "threadId": "t", "text": "fallback field" });
        CodexAppServerDispatcher::route_notification(
            &active,
            &commentary,
            &message_items,
            &phases,
            &reasoning,
            &empty_tokens(),
            "item/reasoning/summaryTextDelta",
            &params,
        )
        .await;

        assert_eq!(rrx.recv().await.unwrap().unwrap(), "fallback field");
    }

    #[tokio::test]
    async fn agent_message_start_closes_reasoning_channel() {
        // Regression guard: when the answer (agentMessage) starts, the
        // reasoning channel must close so its pump finishes and the answer
        // streams live instead of waiting for turn/completed.
        let (active, phases) = empty_active_phases();
        let commentary: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let message_items: ActiveMessageItems = Arc::new(Mutex::new(HashMap::new()));
        let reasoning: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let (rtx, _rrx) = mpsc::channel::<Result<String, DispatchError>>(8);
        reasoning.lock().await.insert("th".to_string(), rtx);
        assert!(reasoning.lock().await.contains_key("th"));

        let params = json!({ "threadId": "th", "item": { "type": "agentMessage" } });
        CodexAppServerDispatcher::route_notification(
            &active,
            &commentary,
            &message_items,
            &phases,
            &reasoning,
            &empty_tokens(),
            "item/started",
            &params,
        )
        .await;

        assert!(
            !reasoning.lock().await.contains_key("th"),
            "reasoning channel must be closed once the answer starts"
        );
    }

    #[tokio::test]
    async fn agent_message_phase_separates_commentary_items_from_final_answer() {
        let (active, phases) = empty_active_phases();
        let commentary: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let message_items: ActiveMessageItems = Arc::new(Mutex::new(HashMap::new()));
        let reasoning: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let (final_tx, mut final_rx) = mpsc::channel::<Result<String, DispatchError>>(8);
        active.lock().await.insert("th".to_string(), final_tx);
        let (commentary_tx, mut commentary_rx) =
            mpsc::channel::<Result<String, DispatchError>>(8);
        commentary
            .lock()
            .await
            .insert("th".to_string(), commentary_tx);

        for (id, delta) in [("c1", "first update"), ("c2", "second update")] {
            CodexAppServerDispatcher::route_notification(
                &active,
                &commentary,
                &message_items,
                &phases,
                &reasoning,
                &empty_tokens(),
                "item/started",
                &json!({
                    "threadId": "th",
                    "item": { "type": "agentMessage", "id": id, "phase": "commentary" }
                }),
            )
            .await;
            CodexAppServerDispatcher::route_notification(
                &active,
                &commentary,
                &message_items,
                &phases,
                &reasoning,
                &empty_tokens(),
                "item/agentMessage/delta",
                &json!({ "threadId": "th", "itemId": id, "delta": delta }),
            )
            .await;
        }

        assert_eq!(commentary_rx.recv().await.unwrap().unwrap(), "first update");
        assert_eq!(
            commentary_rx.recv().await.unwrap().unwrap(),
            "\n\nsecond update",
            "separate Codex commentary items need a visible paragraph boundary"
        );
        assert!(final_rx.try_recv().is_err(), "commentary must not enter final text");

        CodexAppServerDispatcher::route_notification(
            &active,
            &commentary,
            &message_items,
            &phases,
            &reasoning,
            &empty_tokens(),
            "item/started",
            &json!({
                "threadId": "th",
                "item": { "type": "agentMessage", "id": "f1", "phase": "final_answer" }
            }),
        )
        .await;
        assert!(
            commentary_rx.recv().await.is_none(),
            "starting the final answer must close the progress stream immediately"
        );

        CodexAppServerDispatcher::route_notification(
            &active,
            &commentary,
            &message_items,
            &phases,
            &reasoning,
            &empty_tokens(),
            "item/agentMessage/delta",
            &json!({ "threadId": "th", "itemId": "f1", "delta": "formal answer" }),
        )
        .await;
        assert_eq!(final_rx.recv().await.unwrap().unwrap(), "formal answer");
    }

    #[tokio::test]
    async fn phase_missing_falls_back_to_final_answer() {
        let (active, phases) = empty_active_phases();
        let commentary: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let message_items: ActiveMessageItems = Arc::new(Mutex::new(HashMap::new()));
        let reasoning: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let (final_tx, mut final_rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        active.lock().await.insert("th".to_string(), final_tx);
        let (commentary_tx, mut commentary_rx) =
            mpsc::channel::<Result<String, DispatchError>>(4);
        commentary
            .lock()
            .await
            .insert("th".to_string(), commentary_tx);

        CodexAppServerDispatcher::route_notification(
            &active,
            &commentary,
            &message_items,
            &phases,
            &reasoning,
            &empty_tokens(),
            "item/started",
            &json!({ "threadId": "th", "item": { "type": "agentMessage", "id": "legacy" } }),
        )
        .await;
        CodexAppServerDispatcher::route_notification(
            &active,
            &commentary,
            &message_items,
            &phases,
            &reasoning,
            &empty_tokens(),
            "item/agentMessage/delta",
            &json!({ "threadId": "th", "itemId": "legacy", "delta": "legacy answer" }),
        )
        .await;

        assert!(commentary_rx.recv().await.is_none());
        assert_eq!(final_rx.recv().await.unwrap().unwrap(), "legacy answer");
    }

    #[tokio::test]
    async fn completed_item_backfills_text_and_keeps_started_phase() {
        let (active, phases) = empty_active_phases();
        let commentary: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let message_items: ActiveMessageItems = Arc::new(Mutex::new(HashMap::new()));
        let reasoning: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let (final_tx, mut final_rx) = mpsc::channel::<Result<String, DispatchError>>(4);
        active.lock().await.insert("th".to_string(), final_tx);
        let (commentary_tx, mut commentary_rx) =
            mpsc::channel::<Result<String, DispatchError>>(4);
        commentary
            .lock()
            .await
            .insert("th".to_string(), commentary_tx);

        CodexAppServerDispatcher::route_notification(
            &active,
            &commentary,
            &message_items,
            &phases,
            &reasoning,
            &empty_tokens(),
            "item/started",
            &json!({
                "threadId": "th",
                "item": { "type": "agentMessage", "id": "c1", "phase": "commentary" }
            }),
        )
        .await;
        CodexAppServerDispatcher::route_notification(
            &active,
            &commentary,
            &message_items,
            &phases,
            &reasoning,
            &empty_tokens(),
            "item/completed",
            &json!({
                "threadId": "th",
                "item": { "type": "agentMessage", "id": "c1", "text": "completed update" }
            }),
        )
        .await;

        assert_eq!(commentary_rx.recv().await.unwrap().unwrap(), "completed update");
        assert!(final_rx.try_recv().is_err());
    }

    /// Helper — builds the official codex schema-shaped error
    /// notification params. Tests should use this so behavior tracks
    /// the documented protocol, not legacy guess fields.
    fn schema_error_params(
        thread_id: &str,
        turn_id: &str,
        will_retry: bool,
        codex_error_info: Value,
        message: &str,
    ) -> Value {
        json!({
            "error": {
                "message": message,
                "additionalDetails": null,
                "codexErrorInfo": codex_error_info,
            },
            "threadId": thread_id,
            "turnId": turn_id,
            "willRetry": will_retry,
        })
    }

    // ---------- #97 → #99 error scoping tests (updated schema-driven) ----------

    #[tokio::test]
    async fn fatal_error_with_threadid_scopes_to_that_thread_only() {
        let (active, phases) = empty_active_phases();
        let (tx_a, mut rx_a) = mpsc::channel::<Result<String, DispatchError>>(8);
        let (tx_b, mut rx_b) = mpsc::channel::<Result<String, DispatchError>>(8);
        {
            let mut g = active.lock().await;
            g.insert("thread-A".to_string(), tx_a);
            g.insert("thread-B".to_string(), tx_b);
        }

        let params = schema_error_params(
            "thread-A",
            "turn-1",
            false, // willRetry=false → fatal
            json!("usageLimitExceeded"),
            "rate limit hit",
        );
        let (scope, msg) = handle_error_notification(&params, &active, &phases).await;

        assert_eq!(
            scope,
            ErrorScope::Fatal {
                thread_id: "thread-A".to_string(),
                kind: "usageLimitExceeded".to_string(),
            }
        );
        assert_eq!(msg, "rate limit hit");
        // thread-A got the error
        let received = rx_a.recv().await.unwrap();
        match received {
            Err(DispatchError::Backend { message, .. }) => {
                assert!(message.contains("usageLimitExceeded"));
                assert!(message.contains("rate limit hit"));
            }
            other => panic!("expected Backend, got {other:?}"),
        }
        // thread-B is untouched
        assert!(active.lock().await.contains_key("thread-B"));
        assert!(matches!(
            rx_b.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn retryable_error_does_not_drain_turn() {
        // #99 core: willRetry=true must NOT fail the turn. Channel
        // stays alive so subsequent agentMessage deltas / turn/completed
        // can still flow.
        let (active, phases) = empty_active_phases();
        let (tx_a, mut rx_a) = mpsc::channel::<Result<String, DispatchError>>(8);
        let (phase_tx_a, _phase_rx_a) =
            mpsc::channel::<crate::bot::dispatcher::PhaseEvent>(8);
        {
            let mut g = active.lock().await;
            g.insert("thread-A".to_string(), tx_a);
            let mut p = phases.lock().await;
            p.insert("thread-A".to_string(), phase_tx_a);
        }

        let params = schema_error_params(
            "thread-A",
            "turn-1",
            true, // willRetry=true → don't touch
            json!("serverOverloaded"),
            "503 from upstream",
        );
        let (scope, _msg) = handle_error_notification(&params, &active, &phases).await;

        assert_eq!(
            scope,
            ErrorScope::RetryablePending {
                thread_id: "thread-A".to_string(),
                kind: "serverOverloaded".to_string(),
            }
        );
        // Channel still alive in the map.
        assert!(active.lock().await.contains_key("thread-A"));
        assert!(phases.lock().await.contains_key("thread-A"));
        // No backend error pushed to the channel.
        assert!(matches!(
            rx_a.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn codex_error_info_object_form_kind_extraction() {
        // codexErrorInfo can be an object variant like
        // {"httpConnectionFailed": {"httpStatusCode": 503}} — we
        // want to log "httpConnectionFailed" as the kind.
        let (active, phases) = empty_active_phases();
        let (tx_a, _rx_a) = mpsc::channel::<Result<String, DispatchError>>(8);
        {
            let mut g = active.lock().await;
            g.insert("thread-A".to_string(), tx_a);
        }

        let params = schema_error_params(
            "thread-A",
            "turn-1",
            false,
            json!({"httpConnectionFailed": {"httpStatusCode": 503}}),
            "upstream connection dropped",
        );
        let (scope, _msg) = handle_error_notification(&params, &active, &phases).await;
        match scope {
            ErrorScope::Fatal { kind, .. } => assert_eq!(kind, "httpConnectionFailed"),
            other => panic!("expected Fatal with object-form kind, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn error_without_threadid_does_not_drain_any_turn() {
        let (active, phases) = empty_active_phases();
        let (tx_a, mut rx_a) = mpsc::channel::<Result<String, DispatchError>>(8);
        let (tx_b, mut rx_b) = mpsc::channel::<Result<String, DispatchError>>(8);
        {
            let mut g = active.lock().await;
            g.insert("thread-A".to_string(), tx_a);
            g.insert("thread-B".to_string(), tx_b);
        }

        // No threadId — legacy / malformed shape.
        let params = json!({
            "error": { "message": "vague", "codexErrorInfo": "other" },
        });
        let (scope, _msg) = handle_error_notification(&params, &active, &phases).await;

        assert_eq!(scope, ErrorScope::Unscoped);
        assert_eq!(active.lock().await.len(), 2);
        assert!(matches!(
            rx_a.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            rx_b.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn error_with_unknown_threadid_is_scoped_missing_noop() {
        let (active, phases) = empty_active_phases();
        let (tx_a, mut rx_a) = mpsc::channel::<Result<String, DispatchError>>(8);
        {
            let mut g = active.lock().await;
            g.insert("thread-A".to_string(), tx_a);
        }

        let params = schema_error_params(
            "thread-X-doesnt-exist",
            "turn-?",
            false, // would be fatal if thread were live
            json!("other"),
            "stale",
        );
        let (scope, _msg) = handle_error_notification(&params, &active, &phases).await;
        assert_eq!(
            scope,
            ErrorScope::ScopedMissing("thread-X-doesnt-exist".to_string())
        );
        // The live thread-A turn is untouched.
        assert!(active.lock().await.contains_key("thread-A"));
        assert!(matches!(
            rx_a.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn missing_willretry_defaults_to_fatal_conservative() {
        // Defensive: if codex protocol drifts and omits willRetry,
        // we lean fatal (matches pre-#99 behavior so no regression
        // on truly-dead turns when field is missing).
        let (active, phases) = empty_active_phases();
        let (tx_a, mut rx_a) = mpsc::channel::<Result<String, DispatchError>>(8);
        {
            let mut g = active.lock().await;
            g.insert("thread-A".to_string(), tx_a);
        }

        let params = json!({
            "error": { "message": "no willRetry field", "codexErrorInfo": "other" },
            "threadId": "thread-A",
            "turnId": "turn-1",
            // no willRetry
        });
        let (scope, _msg) = handle_error_notification(&params, &active, &phases).await;
        match scope {
            ErrorScope::Fatal { .. } => {}
            other => panic!("expected Fatal default for missing willRetry, got {other:?}"),
        }
        assert!(rx_a.recv().await.is_some());
    }

    #[tokio::test]
    async fn legacy_top_level_message_fallback_still_parses() {
        // Pre-#99 some test/legacy payloads put `message` at top level
        // instead of inside `error`. Don't break those.
        let (active, phases) = empty_active_phases();
        let (tx_a, mut rx_a) = mpsc::channel::<Result<String, DispatchError>>(8);
        {
            let mut g = active.lock().await;
            g.insert("thread-A".to_string(), tx_a);
        }

        let params = json!({
            "message": "legacy top-level message",
            "threadId": "thread-A",
            // no error object, no willRetry
        });
        let (_scope, msg) = handle_error_notification(&params, &active, &phases).await;
        assert_eq!(msg, "legacy top-level message");
        // willRetry missing → fatal (conservative) → turn drained
        assert!(rx_a.recv().await.is_some());
    }

    #[tokio::test]
    async fn missing_message_field_defaults_to_unknown() {
        let (active, phases) = empty_active_phases();
        let (tx_a, mut rx_a) = mpsc::channel::<Result<String, DispatchError>>(8);
        {
            let mut g = active.lock().await;
            g.insert("thread-A".to_string(), tx_a);
        }

        let params = json!({
            "error": { "codexErrorInfo": "other" }, // no message
            "threadId": "thread-A",
            "turnId": "turn-1",
            "willRetry": false,
        });
        let (_scope, msg) = handle_error_notification(&params, &active, &phases).await;
        assert_eq!(msg, "unknown error");
    }

    #[tokio::test]
    async fn fatal_error_also_clears_phases_entry() {
        let (active, phases) = empty_active_phases();
        let (tx_a, _rx_a) = mpsc::channel::<Result<String, DispatchError>>(8);
        let (phase_tx_a, _phase_rx_a) =
            mpsc::channel::<crate::bot::dispatcher::PhaseEvent>(8);
        {
            let mut g = active.lock().await;
            g.insert("thread-A".to_string(), tx_a);
            let mut p = phases.lock().await;
            p.insert("thread-A".to_string(), phase_tx_a);
        }

        let params = schema_error_params(
            "thread-A",
            "turn-1",
            false,
            json!("internalServerError"),
            "x",
        );
        let _ = handle_error_notification(&params, &active, &phases).await;
        assert!(!active.lock().await.contains_key("thread-A"));
        assert!(!phases.lock().await.contains_key("thread-A"));
    }

    #[tokio::test]
    async fn extract_codex_error_kind_handles_string_and_object_and_missing() {
        // String form
        let s = json!({"codexErrorInfo": "contextWindowExceeded"});
        assert_eq!(extract_codex_error_kind(&s), "contextWindowExceeded");
        // Object form
        let o = json!({"codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 502}}});
        assert_eq!(extract_codex_error_kind(&o), "httpConnectionFailed");
        // Missing field
        let m = json!({"message": "no info"});
        assert_eq!(extract_codex_error_kind(&m), "unknown");
    }

    // ---------- existing parse_command tests ----------

    #[test]
    fn parse_command_v2_string_form() {
        let p = json!({ "command": "git status" });
        assert_eq!(parse_command_pattern(&p), Some("git status".to_string()));
    }

    #[test]
    fn parse_command_v1_array_form() {
        let p = json!({ "command": ["git", "status"] });
        assert_eq!(parse_command_pattern(&p), Some("git status".to_string()));
    }

    #[test]
    fn parse_command_returns_none_for_missing() {
        let p = json!({});
        assert_eq!(parse_command_pattern(&p), None);
    }

    #[test]
    fn the_execpolicy_proposal_is_read_only_when_codex_sent_one() {
        let p = json!({"command": "x", "proposedExecpolicyAmendment": ["bash", "scripts/run_detached.sh"]});
        assert_eq!(
            proposed_execpolicy_amendment(&p).as_deref(),
            Some(r#"["bash","scripts/run_detached.sh"]"#)
        );
        assert_eq!(proposed_execpolicy_amendment(&json!({"command": "x"})), None);
        assert_eq!(
            proposed_execpolicy_amendment(&json!({"proposedExecpolicyAmendment": null})),
            None
        );
        assert_eq!(
            proposed_execpolicy_amendment(&json!({"proposedExecpolicyAmendment": []})),
            None
        );
    }

    #[test]
    fn build_tool_request_shell_v2() {
        let p = json!({"command": "git status", "reason": "查狀態"});
        let req =
            build_tool_request("travel", "item/commandExecution/requestApproval", &p).unwrap();
        assert_eq!(req.agent, "travel");
        assert_eq!(req.vendor, "codex");
        assert_eq!(req.description, "查狀態");
        match req.tool {
            ToolKind::Shell { pattern } => assert_eq!(pattern, "git status"),
            other => panic!("expected Shell, got {:?}", other),
        }
    }

    #[test]
    fn build_tool_request_file_write() {
        let p = json!({"path": "./CONTEXT.md"});
        let req = build_tool_request("travel", "item/fileChange/requestApproval", &p).unwrap();
        match req.tool {
            ToolKind::FileWrite { path } => assert_eq!(path, "./CONTEXT.md"),
            other => panic!("expected FileWrite, got {:?}", other),
        }
    }

    #[test]
    fn build_tool_request_unknown_method_returns_none() {
        let p = json!({});
        assert!(build_tool_request("a", "totally/made/up", &p).is_none());
    }

    // ---------- reverse_lookup_agent: ephemeral fallback (part A) ----------

    fn empty_caches() -> (ThreadCache, EphemeralThreads) {
        (
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(std::sync::Mutex::new(HashMap::new())),
        )
    }

    #[tokio::test]
    async fn reverse_lookup_finds_conversation_thread() {
        let (threads, ephemeral) = empty_caches();
        threads
            .lock()
            .await
            .insert("travel".to_string(), "thr_conv".to_string());
        assert_eq!(
            reverse_lookup_agent(&threads, &ephemeral, "thr_conv"),
            Some("travel".to_string())
        );
    }

    #[test]
    fn reverse_lookup_finds_ephemeral_thread() {
        // The real bug: an ephemeral (cron) turn's thread is NOT in `threads`,
        // so before part A this returned None → agent = "<unknown>". Now the
        // ephemeral side map resolves it.
        let (threads, ephemeral) = empty_caches();
        ephemeral
            .lock()
            .unwrap()
            .insert("thr_eph".to_string(), "travel".to_string());
        assert_eq!(
            reverse_lookup_agent(&threads, &ephemeral, "thr_eph"),
            Some("travel".to_string())
        );
    }

    #[test]
    fn reverse_lookup_unknown_thread_returns_none() {
        let (threads, ephemeral) = empty_caches();
        assert_eq!(reverse_lookup_agent(&threads, &ephemeral, "nope"), None);
    }

    #[test]
    fn ephemeral_guard_removes_entry_on_drop() {
        // Simulates one ephemeral turn's lifecycle: while the guard is alive the
        // reader can reverse-lookup the agent; once the turn ends (guard drops)
        // the entry is gone so the map never leaks across turns.
        let (threads, ephemeral) = empty_caches();
        {
            ephemeral
                .lock()
                .unwrap()
                .insert("thr_eph".to_string(), "travel".to_string());
            let _guard = EphemeralTurnGuard {
                map: ephemeral.clone(),
                thread_id: "thr_eph".to_string(),
            };
            assert_eq!(
                reverse_lookup_agent(&threads, &ephemeral, "thr_eph"),
                Some("travel".to_string())
            );
        }
        // Guard dropped → entry removed.
        assert_eq!(reverse_lookup_agent(&threads, &ephemeral, "thr_eph"), None);
        assert!(ephemeral.lock().unwrap().is_empty());
    }

    #[test]
    fn map_decision_v2_uses_accept_decline() {
        let m = "item/commandExecution/requestApproval";
        assert_eq!(
            map_decision_to_codex(m, Decision::AllowOnce),
            json!({"decision": "accept"})
        );
        assert_eq!(
            map_decision_to_codex(m, Decision::AllowAlways),
            json!({"decision": "acceptForSession"})
        );
        assert_eq!(
            map_decision_to_codex(m, Decision::DenyOnce),
            json!({"decision": "decline"})
        );
        assert_eq!(
            map_decision_to_codex(m, Decision::DenyAlways),
            json!({"decision": "decline"})
        );
    }

    #[test]
    fn map_decision_v1_uses_approved_denied() {
        let m = "execCommandApproval";
        assert_eq!(
            map_decision_to_codex(m, Decision::AllowOnce),
            json!({"decision": "approved"})
        );
        assert_eq!(
            map_decision_to_codex(m, Decision::DenyOnce),
            json!({"decision": "denied"})
        );
    }

    #[test]
    fn effort_mapping_matches_codex_cli() {
        // Symmetric mapping to CodexCliDispatcher.effort_to_codex_reasoning —
        // both target the same backend reasoning tier strings.
        assert_eq!(
            CodexAppServerDispatcher::effort_to_app_server(EffortLevel::L1),
            "minimal"
        );
        assert_eq!(
            CodexAppServerDispatcher::effort_to_app_server(EffortLevel::L5),
            "xhigh"
        );
    }
}

#[cfg(test)]
mod compaction_refresh_tests {
    use super::*;
    #[test]
    fn completion_refreshes_once_per_thread_and_coalesces_manual_auto() {
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let params = json!({"threadId":"one","item":{"type":"contextCompaction"}});
        CodexAppServerDispatcher::note_compaction(&pending, "item/started", &params);
        assert!(!CodexAppServerDispatcher::take_compaction(&pending, "one"));
        CodexAppServerDispatcher::note_compaction(&pending, "item/completed", &params);
        CodexAppServerDispatcher::note_compaction(&pending, "thread/compacted", &params);
        assert!(!CodexAppServerDispatcher::take_compaction(
            &pending, "other"
        ));
        assert!(CodexAppServerDispatcher::take_compaction(&pending, "one"));
        assert!(!CodexAppServerDispatcher::take_compaction(&pending, "one"));
        CodexAppServerDispatcher::note_compaction(&pending, "item/completed", &params);
        assert!(CodexAppServerDispatcher::take_compaction(&pending, "one"));
    }
    #[test]
    fn production_reader_and_turn_input_wire_compaction_refresh() {
        let src = include_str!("codex_app_server.rs");
        let body = src.split("#[cfg(test)]").next().unwrap();
        let note = ["Self::", "note_compaction(&pending_reinject_for_reader"].concat();
        assert!(
            body.contains(&note),
            "reader must observe completed automatic compaction"
        );
        let start = body.find("fn build_turn_input(").unwrap();
        let end = body[start..].find("fn compose_turn_input(").unwrap() + start;
        let turn = &body[start..end];
        assert!(turn.contains(&["Self::", "take_compaction("].concat()));
        assert!(
            turn.contains(&["self.", "build_developer_instructions(agent)"].concat()),
            "refresh must use the same full fixed-context producer as startup"
        );
    }
    async fn compaction_fixture(mode: &str) -> (tempfile::TempDir, std::path::PathBuf, CodexAppServerDispatcher, LoadedAgent) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-codex");
        let code = r#"#!/usr/bin/python3
import sys,json,pathlib,time,os
base=pathlib.Path(sys.argv[0]); mode=base.with_suffix('.mode').read_text(); starts=0; parent_pid=os.getppid()
def event(m,p): print(json.dumps({'method':m,'params':p}),flush=True)
def reply(r,v): print(json.dumps({'id':r['id'],'result':v}),flush=True)
def compact():
    event('turn/completed',{'threadId':'thread-probe','turn':{'id':'old','status':'completed'}})
    p={'threadId':'thread-probe','turnId':'compact-new','item':{'id':'ci','type':'contextCompaction'}}
    event('item/started',p)
    base.with_suffix('.waiting').touch()
    while not base.with_suffix('.release').exists():
        if os.getppid()==1: sys.exit(0)
        time.sleep(.005)
    if mode=='eof': sys.exit(0)
    event('item/completed',p)
    event('turn/completed',{'threadId':'thread-probe','turn':{'id':'compact-new','status':'failed' if mode=='failed' else 'completed'}})
for line in sys.stdin:
    r=json.loads(line)
    with open(str(base)+'.requests','a') as f: f.write(json.dumps(r)+'\n')
    if 'id' not in r: continue
    m=r['method']
    if m=='thread/start': reply(r,{'thread':{'id':'thread-probe'}})
    elif m=='thread/compact/start': reply(r,{}); compact()
    elif m=='turn/start':
        starts+=1
        if mode=='overflow':
            reply(r,{'turn':{'id':'overflowed'}})
            while not base.with_suffix('.release').exists():
                if os.getppid()!=parent_pid or not base.parent.exists(): sys.exit(0)
                time.sleep(.001)
            event('error',{'threadId':'thread-probe','turnId':'overflowed','willRetry':False,'error':{'message':'context window exceeded','codexErrorInfo':'contextWindowExceeded'}})
        elif starts==1 or mode=='twice':
            if mode=='early': compact()
            msg='failed to submit turn input: ActiveTurnNotSteerable { turn_kind: Compact }' if mode!='other' else 'unrelated backend error'
            print(json.dumps({'id':r['id'],'error':{'code':-32603,'message':msg}}),flush=True)
            if starts==1 and mode not in ('other','early'): compact()
        else:
            reply(r,{'turn':{'id':'user-new'}})
            event('item/agentMessage/delta',{'threadId':'thread-probe','turnId':'user-new','itemId':'answer','delta':'done'})
            event('turn/completed',{'threadId':'thread-probe','turn':{'id':'user-new','status':'completed'}})
    else: reply(r,{})
"#;
        std::fs::write(&script, code).unwrap();
        std::fs::write(script.with_extension("mode"), mode).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = CodexAppServerDispatcher::new(&script).await.unwrap();
        let agent = LoadedAgent {
            handle: crate::agents::AgentHandle { name: "probe".into(), repo_path: dir.path().into() },
            boundary: Default::default(), persistent_session: false, routing: Default::default(), thread_id: 0,
        };
        (dir, script, d, agent)
    }

    #[tokio::test]
    async fn lifecycle_fake_overflow_exits_when_fixture_removed() {
        let (dir, _, d, agent) = compaction_fixture("overflow").await;
        let handle = d.dispatch_streaming(&agent, "owner", "work", EffortLevel::default()).await.unwrap();
        // Simulate unwinding the test before it writes the release marker.
        dir.close().unwrap();
        let mut child = d._child.lock().await;
        let exited = timeout(Duration::from_secs(3), child.wait()).await.is_ok();
        if !exited { child.kill().await.unwrap(); }
        drop(child);
        drop(handle);
        assert!(exited, "fake overflow server survived the discarded fixture");
    }

    async fn wait_for_file(path: std::path::PathBuf) {
        timeout(Duration::from_secs(3), async {
            while !path.exists() { tokio::time::sleep(Duration::from_millis(5)).await; }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn lifecycle_codex_error_retires_old_completion_before_return() {
        let (_dir, script, d, agent) = compaction_fixture("overflow").await;
        let handle = d.dispatch_streaming(&agent, "owner", "test", Default::default()).await.unwrap();
        // Poll the old completion once, then deliver an error within its 50ms sleep.
        tokio::task::yield_now().await;
        std::fs::write(script.with_extension("release"), "go").unwrap();
        let result = handle.collect_response("probe").await;
        let old_route_survived = d.active_message_items.lock().await.contains_key("thread-probe");
        d._child.lock().await.kill().await.unwrap();
        assert!(crate::bot::dispatcher::is_overflow_error(&result.unwrap_err()));
        assert!(!old_route_survived,
            "batch error returned while the old completion still owns this thread");
    }

    #[tokio::test]
    async fn compaction_busy_waits_then_retries_once_with_fresh_context() {
        for mode in ["retry", "early", "twice", "failed", "eof", "ephemeral"] {
            let (_dir, script, d, agent) = compaction_fixture(mode).await;
            let run = async {
                if mode=="ephemeral" { d.dispatch_ephemeral(&agent,"owner","work",EffortLevel::default()).await }
                else { d.dispatch(&agent, "owner", "work").await }
            };
            tokio::pin!(run);
            tokio::select! {
                result = &mut run => panic!("{mode}: completed before compact finished: {result:?}"),
                _ = wait_for_file(script.with_extension("waiting")) => {}
            }
            assert!(timeout(Duration::from_millis(100), &mut run).await.is_err(), "{mode}: stale completion released the wait");
            std::fs::write(script.with_extension("release"), "").unwrap();
            let result = timeout(Duration::from_secs(3), &mut run).await.unwrap();
            if mode=="retry" || mode=="early" || mode=="ephemeral" { assert_eq!(result.unwrap().text, "done"); }
            else { assert!(result.is_err(), "{mode}"); }
            let requests = std::fs::read_to_string(script.with_file_name("fake-codex.requests")).unwrap();
            let starts: Vec<Value> = requests.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|r| r["method"]=="turn/start").collect();
            let expected = if mode=="failed" || mode=="eof" {1} else {2};
            assert_eq!(starts.len(),expected,"{mode}");
            if expected==2 { assert!(starts[1]["params"]["input"][0]["text"].as_str().unwrap().contains("Fixed context refreshed after compaction")); }
            let _ = d._child.lock().await.kill().await;
        }
    }

    #[tokio::test]
    async fn compaction_proactive_requires_matching_lifecycle() {
        let (_dir, script, d, agent) = compaction_fixture("proactive").await;
        let control=crate::bot::turn_control::Control::new();
        let run = crate::bot::turn_control::CURRENT.scope(control.clone(),d.compact(&agent)); tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("early: {result:?}"),
            _ = wait_for_file(script.with_extension("waiting")) => {}
        }
        assert!(timeout(Duration::from_millis(100), &mut run).await.is_err());
        assert!(d.active_message_items.lock().await.get("thread-probe")
            .and_then(|state|state.control.as_ref()).is_some_and(|c|Arc::ptr_eq(c,&control)),
            "compaction activity must reach the current turn's control");
        assert_eq!(d.active_message_items.lock().await.get("thread-probe").unwrap().turn_id.as_deref(),
            Some("compact-new"), "cancellation must target the compaction, not the stale turn");
        std::fs::write(script.with_extension("release"), "").unwrap();
        assert!(matches!(timeout(Duration::from_secs(3),run).await.unwrap().unwrap(),CompactionOutcome::CompactedReinjectNeeded));
        d._child.lock().await.kill().await.unwrap();
    }

    #[tokio::test]
    async fn compaction_wait_cancel_or_other_error_never_resubmits() {
        for mode in ["cancel", "other"] {
            let (_dir, script, d, agent) = compaction_fixture(mode).await;
            let control=crate::bot::turn_control::Control::new();
            let run=crate::bot::turn_control::CURRENT.scope(control.clone(),d.dispatch(&agent,"owner","work"));
            tokio::pin!(run);
            if mode=="cancel" {
                tokio::select! {
                    result=&mut run => panic!("early: {result:?}"),
                    _=wait_for_file(script.with_extension("waiting"))=>{}
                }
                control.cancel();
            }
            let result=timeout(Duration::from_secs(3),run).await.unwrap();
            assert!(result.is_err());
            if mode=="cancel" {assert!(matches!(result,Err(DispatchError::Cancelled(_))));}
            let requests=std::fs::read_to_string(script.with_file_name("fake-codex.requests")).unwrap();
            assert_eq!(requests.lines().filter(|l| l.contains("turn/start")).count(),1);
            d._child.lock().await.kill().await.unwrap();
        }
    }

    #[tokio::test]
    async fn compaction_wait_timeout_does_not_reset_budget_or_resubmit() {
        let (_dir, script, mut d, agent) = compaction_fixture("timeout").await;
        d.turn_timeout=Duration::from_millis(250);
        let result=timeout(Duration::from_secs(3),d.dispatch(&agent,"owner","work")).await.unwrap();
        assert!(matches!(result,Err(DispatchError::Timeout(_))),"{result:?}");
        let requests=std::fs::read_to_string(script.with_file_name("fake-codex.requests")).unwrap();
        assert_eq!(requests.lines().filter(|l| l.contains("turn/start")).count(),1);
        assert!(d.compactions.lock().unwrap().is_empty());
        d._child.lock().await.kill().await.unwrap();
    }

    #[test]
    fn compaction_observer_correlates_thread_turn_and_item() {
        let watches: CompactionWatches=Arc::new(std::sync::Mutex::new(HashMap::new()));
        let (tx,rx)=watch::channel(CompactionProgress::default());
        watches.lock().unwrap().insert("t".into(),tx);
        let item=json!({"threadId":"t","turnId":"new","item":{"type":"contextCompaction","id":"i"}});
        CodexAppServerDispatcher::observe_compaction(&watches,"item/started",&item);
        for (thread,turn,id) in [("other","new","i"),("t","old","i"),("t","new","wrong")] {
            CodexAppServerDispatcher::observe_compaction(&watches,"item/completed",
                &json!({"threadId":thread,"turnId":turn,"item":{"type":"contextCompaction","id":id}}));
        }
        assert!(!rx.borrow().item_done);
        CodexAppServerDispatcher::observe_compaction(&watches,"item/completed",&item);
        assert!(rx.borrow().item_done);
        for (thread,turn) in [("other","new"),("t","old")] {
            CodexAppServerDispatcher::observe_compaction(&watches,"turn/completed",
                &json!({"threadId":thread,"turn":{"id":turn,"status":"completed"}}));
        }
        assert_eq!(rx.borrow().outcome,None);
        CodexAppServerDispatcher::observe_compaction(&watches,"turn/completed",
            &json!({"threadId":"t","turn":{"id":"new","status":"completed"}}));
        assert_eq!(rx.borrow().outcome,Some(true));
        CodexAppServerDispatcher::observe_compaction(&watches,"turn/completed",
            &json!({"threadId":"t","turn":{"id":"new","status":"failed"}}));
        assert_eq!(rx.borrow().outcome,Some(true),"duplicate terminal event cannot overwrite settled outcome");
    }

    /// Exercise the real RPC writer/reader and dispatcher. No real model/login.
    #[tokio::test]
    async fn turn_controls_interrupt_only_the_requested_app_server_turn() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-codex");
        let code = r#"#!/usr/bin/python3
import sys,json
log=sys.argv[0]+'.requests'
for line in sys.stdin:
    r=json.loads(line)
    with open(log,'a') as f: f.write(json.dumps(r)+'\n')
    if 'id' not in r: continue
    m=r['method']; p=r.get('params',{})
    value={}
    if m.startswith('thread/'): value={'thread':{'id':'thread-probe'}}
    if m=='turn/start': value={'turn':{'id':'turn-probe'}}
    print(json.dumps({'id':r['id'],'result':value}),flush=True)
    if m=='turn/interrupt':
        print(json.dumps({'method':'turn/completed','params':{'threadId':p['threadId'],'turn':{'id':p['turnId'],'status':'interrupted'}}}),flush=True)
"#;
        std::fs::write(&script, code).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = CodexAppServerDispatcher::new(&script).await.unwrap();
        let agent = LoadedAgent {
            handle: crate::agents::AgentHandle { name: "probe".into(), repo_path: dir.path().into() },
            boundary: Default::default(), persistent_session: false, routing: Default::default(), thread_id: 0,
        };
        let c = crate::bot::turn_control::Control::new();
        let handle = crate::bot::turn_control::CURRENT.scope(c.clone(),
            d.dispatch_streaming(&agent, "owner", "work", EffortLevel::default())).await.unwrap();
        assert!(d.active_message_items.lock().await.get("thread-probe")
            .and_then(|state|state.control.as_ref()).is_some_and(|state|Arc::ptr_eq(state,&c)),
            "started input activity must reach the current turn's control");
        // An unrelated thread shares the same server; it must remain registered.
        let (other, _rx) = mpsc::channel(1);
        d.active_turns.lock().await.insert("unrelated".into(), other);
        c.cancel();
        let result = timeout(Duration::from_secs(3), handle.collect_response("probe")).await.unwrap();
        assert!(matches!(result, Err(DispatchError::Cancelled(_))), "{result:?}");
        assert!(d.active_turns.lock().await.contains_key("unrelated"));
        assert!(!d.active_turns.lock().await.contains_key("thread-probe"));
        let requests = std::fs::read_to_string(script.with_file_name("fake-codex.requests")).unwrap();
        let stop: Value = requests.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|r| r["method"] == "turn/interrupt").unwrap();
        assert_eq!(stop["params"], json!({"threadId":"thread-probe","turnId":"turn-probe"}));
        d._child.lock().await.kill().await.unwrap();
    }

    /// A gate that waits for a person who is not there.
    struct ParkedGate {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        asked_by: Arc<std::sync::Mutex<Option<Option<Arc<crate::bot::turn_control::Control>>>>>,
    }
    #[async_trait]
    impl ApprovalGate for ParkedGate {
        async fn check_and_approve(&self, _req: ToolRequest) -> Decision {
            *self.asked_by.lock().unwrap() = Some(crate::bot::turn_control::current());
            self.entered.notify_one();
            self.release.notified().await;
            Decision::AllowOnce
        }
        async fn has_denials(&self, _agent: &str, _vendor: &str) -> bool { false }
    }

    #[tokio::test]
    async fn an_unanswered_permission_card_does_not_stop_the_reader() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-codex");
        let code = r#"#!/usr/bin/python3
import sys,json
log=sys.argv[0]+'.requests'
for line in sys.stdin:
    r=json.loads(line)
    with open(log,'a') as f: f.write(json.dumps(r)+'\n')
    if 'id' not in r or 'method' not in r: continue
    m=r['method']; p=r.get('params',{})
    value={}
    if m.startswith('thread/'): value={'thread':{'id':'thread-probe'}}
    if m=='turn/start': value={'turn':{'id':'turn-probe'}}
    print(json.dumps({'id':r['id'],'result':value}),flush=True)
    if m=='turn/start':
        print(json.dumps({'id':900,'method':'item/commandExecution/requestApproval','params':{'threadId':'thread-probe','command':'ls'}}),flush=True)
    if m=='turn/interrupt':
        print(json.dumps({'method':'turn/completed','params':{'threadId':p['threadId'],'turn':{'id':p['turnId'],'status':'interrupted'}}}),flush=True)
"#;
        std::fs::write(&script, code).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = CodexAppServerDispatcher::new(&script).await.unwrap();
        let gate = ParkedGate { entered: Default::default(), release: Default::default(), asked_by: Default::default() };
        let (entered, release, asked_by) = (gate.entered.clone(), gate.release.clone(), gate.asked_by.clone());
        d.set_approval_gate(Arc::new(gate)).await;
        let agent = LoadedAgent {
            handle: crate::agents::AgentHandle { name: "probe".into(), repo_path: dir.path().into() },
            boundary: Default::default(), persistent_session: false, routing: Default::default(), thread_id: 0,
        };
        let c = crate::bot::turn_control::Control::new();
        let handle = crate::bot::turn_control::CURRENT.scope(c.clone(),
            d.dispatch_streaming(&agent, "owner", "work", EffortLevel::default())).await.unwrap();
        timeout(Duration::from_secs(3), entered.notified()).await.expect("the gate was never asked");
        // The gate is asked on behalf of the turn that asked, so a card can
        // stop that turn's clock and see its ⏹.
        let asked_by = asked_by.lock().unwrap().clone().unwrap();
        assert!(asked_by.is_some_and(|turn| Arc::ptr_eq(&turn, &c)),
            "the gate ran outside the asking turn's control");
        // Nobody answers. ⏹ must still be heard: its RPC response and the
        // completion notice both arrive on the stream the reader owns.
        c.cancel();
        let result = timeout(Duration::from_secs(3), handle.collect_response("probe")).await
            .expect("the reader was waiting on the permission card and never read the stop");
        assert!(matches!(result, Err(DispatchError::Cancelled(_))), "{result:?}");
        // And when the answer does come, codex is told, under the id it asked with.
        release.notify_one();
        let log = script.with_file_name("fake-codex.requests");
        let answer = timeout(Duration::from_secs(3), async {
            loop {
                let found = std::fs::read_to_string(&log).unwrap_or_default().lines()
                    .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                    .find(|r| r["id"] == 900 && r.get("method").is_none());
                if let Some(found) = found { return found; }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("codex never got an answer to its approval request");
        assert_eq!(answer["result"], json!({"decision":"accept"}));
        d._child.lock().await.kill().await.unwrap();
    }

    #[tokio::test]
    async fn turn_controls_ignore_stale_completion_for_a_new_turn() {
        let active = Arc::new(Mutex::new(HashMap::new()));
        let (tx, _rx) = mpsc::channel(1);
        active.lock().await.insert("thread".into(), tx);
        let items = Arc::new(Mutex::new(HashMap::new()));
        items.lock().await.insert("thread".into(), ThreadMessageItems { turn_id: Some("new".into()), ..Default::default() });
        CodexAppServerDispatcher::route_notification(&active, &Arc::new(Mutex::new(HashMap::new())), &items,
            &Arc::new(Mutex::new(HashMap::new())), &Arc::new(Mutex::new(HashMap::new())), &Arc::new(std::sync::Mutex::new(HashMap::new())),
            "turn/completed", &json!({"threadId":"thread","turn":{"id":"old"}})).await;
        assert!(active.lock().await.contains_key("thread"));
    }

    #[tokio::test]
    async fn turn_controls_unknown_turn_id_blocks_new_and_reset_sessions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-codex");
        std::fs::write(&script, r#"#!/usr/bin/python3
import sys,json
for line in sys.stdin:
    r=json.loads(line)
    if 'id' in r:
        response={'id':r['id'],'error':{'code':-1,'message':'overflow'}} if r['method']=='turn/start' else {'id':r['id'],'result':{}}
        print(json.dumps(response),flush=True)
"#).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = CodexAppServerDispatcher::new(&script).await.unwrap();
        let (tx, _rx) = mpsc::channel(1);
        d.active_turns.lock().await.insert("old".into(), tx);
        d.active_message_items.lock().await.insert("old".into(), ThreadMessageItems::default());
        let err = d.interrupt_turn("old", "probe", None).await;
        assert!(matches!(err, DispatchError::StopUnconfirmed { .. }));
        assert!(d.check_turn_control("different-thread", "probe").await.is_err());
        assert!(d.check_turn_control("other", "other-agent").await.is_ok());
        let agent = LoadedAgent {
            handle: crate::agents::AgentHandle { name: "probe".into(), repo_path: dir.path().into() },
            boundary: Default::default(), persistent_session: false, routing: Default::default(), thread_id: 0,
        };
        assert!(d.reset_session(&agent).await.is_err());
        CodexAppServerDispatcher::route_notification(&d.active_turns,&d.active_commentary,&d.active_message_items,&d.active_phases,&d.active_reasoning,&d.thread_tokens,
            "turn/completed", &json!({"threadId":"old","turn":{"id":"late","status":"interrupted"}})).await;
        assert!(d.check_turn_control("new", "probe").await.is_ok());
        let budget=crate::bot::turn_control::Budget::new(Duration::from_secs(10));
        assert!(d.controlled_start("rejected","probe",&budget,"turn/start",json!({}),CodexAppServerDispatcher::CONTROL_TIMEOUT,false).await.is_err());
        assert!(d.check_turn_control("new", "probe").await.is_ok());
        d._child.lock().await.kill().await.unwrap();
    }

    #[tokio::test]
    async fn turn_controls_require_completion_not_just_a_closed_route() {
        let active = Arc::new(Mutex::new(HashMap::new()));
        let (tx, _rx) = mpsc::channel(8);
        active.lock().await.insert("thread".into(), tx);
        let items = Arc::new(Mutex::new(HashMap::new()));
        items.lock().await.insert("thread".into(), ThreadMessageItems { turn_id: Some("turn".into()), ..Default::default() });
        let commentary=Arc::new(Mutex::new(HashMap::new()));
        let phases=Arc::new(Mutex::new(HashMap::new()));
        let reasoning=Arc::new(Mutex::new(HashMap::new()));
        let tokens=Arc::new(std::sync::Mutex::new(HashMap::new()));
        CodexAppServerDispatcher::route_notification(&active,&commentary,&items,&phases,&reasoning,&tokens,
            "error", &json!({"threadId":"thread","turnId":"turn","willRetry":false,"error":{"message":"failed","codexErrorInfo":"other"}})).await;
        assert!(!active.lock().await.contains_key("thread"));
        assert!(!items.lock().await.get("thread").unwrap().completion_seen);
        CodexAppServerDispatcher::route_notification(&active,&commentary,&items,&phases,&reasoning,&tokens,
            "turn/completed", &json!({"threadId":"thread","turn":{"id":"turn","status":"interrupted"}})).await;
        assert!(items.lock().await.get("thread").unwrap().completion_seen);
    }

    #[tokio::test]
    async fn turn_controls_start_cancellation_preserves_late_completion_route() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-codex");
        std::fs::write(&script, r#"#!/usr/bin/python3
import sys,json
for line in sys.stdin:
    r=json.loads(line)
    with open(sys.argv[0]+'.requests','a') as f: f.write(json.dumps(r)+'\n')
    if 'id' not in r or r['method']=='turn/start': continue
    v={'thread':{'id':'thread-probe'}} if r['method'].startswith('thread/') else {}
    print(json.dumps({'id':r['id'],'result':v}),flush=True)
"#).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = CodexAppServerDispatcher::new(&script).await.unwrap();
        let agent = LoadedAgent {
            handle: crate::agents::AgentHandle { name: "probe".into(), repo_path: dir.path().into() },
            boundary: Default::default(), persistent_session: false, routing: Default::default(), thread_id: 0,
        };
        let c = crate::bot::turn_control::Control::new();
        let cancel = c.clone();
        let log=script.with_file_name("fake-codex.requests");
        let stopper = tokio::spawn(async move {
            timeout(Duration::from_secs(3), async {
                while !std::fs::read_to_string(&log).unwrap_or_default().contains("turn/start") {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }).await.unwrap();
            cancel.cancel();
        });
        let result=crate::bot::turn_control::CURRENT.scope(c,
            timeout(Duration::from_secs(15), d.dispatch_streaming(&agent,"owner","work",EffortLevel::default()))).await.unwrap();
        stopper.await.unwrap();
        assert!(matches!(result, Err(DispatchError::StopUnconfirmed { .. })));
        assert!(d.check_turn_control("next","probe").await.is_err());
        assert!(d.active_message_items.lock().await.contains_key("thread-probe"), "start error discarded uncertain completion route");
        CodexAppServerDispatcher::route_notification(&d.active_turns,&d.active_commentary,&d.active_message_items,&d.active_phases,&d.active_reasoning,&d.thread_tokens,
            "turn/completed", &json!({"threadId":"thread-probe","turn":{"id":"late","status":"interrupted"}})).await;
        assert!(d.check_turn_control("next","probe").await.is_ok());
        assert!(d.pending.lock().await.is_empty());
        d._child.lock().await.kill().await.unwrap();
    }

    #[tokio::test]
    async fn turn_controls_stop_before_start_does_not_lock_agent() {
        let dir=tempfile::tempdir().unwrap();
        let script=dir.path().join("fake-codex");
        // Other tests can fork while the source is open for writing. Only
        // the installer opens the executable for writing, avoiding ETXTBSY.
        let source = dir.path().join("fake-codex.src");
        std::fs::write(&source,r#"#!/usr/bin/python3
import sys,json
for line in sys.stdin:
    r=json.loads(line)
    if 'id' in r: print(json.dumps({'id':r['id'],'result':{}}),flush=True)
"#).unwrap();
        let installed = std::process::Command::new("install")
            .args(["-m", "755"])
            .arg(&source)
            .arg(&script)
            .status()
            .expect("install fake-codex");
        assert!(installed.success(), "could not install fake-codex");
        let d=CodexAppServerDispatcher::new(&script).await.unwrap();
        for queued in [false, true] {
            let c=crate::bot::turn_control::Control::new();
            let held = if queued { Some(d.pending.lock().await) } else { None };
            let stop=c.clone();
            if !queued { c.cancel(); }
            let stopper=tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                stop.cancel();
            });
            let result=crate::bot::turn_control::CURRENT.scope(c.clone(),async {
                let budget=crate::bot::turn_control::Budget::new(Duration::from_secs(10));
                d.controlled_start("never","probe",&budget,"turn/start",json!({"threadId":"never"}),CodexAppServerDispatcher::TURN_TIMEOUT,false).await
            }).await;
            drop(held);
            stopper.await.unwrap();
            assert!(matches!(result,Err(DispatchError::Cancelled(_))), "{result:?}");
            assert!(d.check_turn_control("next","probe").await.is_ok());
            assert!(d.pending.lock().await.is_empty());
        }
        d._child.lock().await.kill().await.unwrap();
    }

    #[tokio::test]
    async fn turn_controls_unsent_start_preserves_compaction_reinjection() {
        use std::os::unix::fs::PermissionsExt;
        let dir=tempfile::tempdir().unwrap();let script=dir.path().join("fake-codex");
        std::fs::write(&script,r#"#!/usr/bin/python3
import sys,json
for line in sys.stdin:
    r=json.loads(line)
    if 'id' in r: print(json.dumps({'id':r['id'],'result':{'thread':{'id':'thread-probe'}}}),flush=True)
"#).unwrap();
        std::fs::set_permissions(&script,std::fs::Permissions::from_mode(0o755)).unwrap();
        let d=CodexAppServerDispatcher::new(&script).await.unwrap();
        let agent=LoadedAgent {
            handle:crate::agents::AgentHandle { name:"probe".into(),repo_path:dir.path().into() },
            boundary:Default::default(),persistent_session:false,routing:Default::default(),thread_id:0,
        };
        let tid=d.ensure_thread_for(&agent).await.unwrap();
        d.pending_reinject.lock().unwrap().insert(tid.clone(),String::new());
        let held=d.active_turns.lock().await;
        let c=crate::bot::turn_control::Control::new();
        let future=crate::bot::turn_control::CURRENT.scope(c.clone(),
            d.dispatch_streaming(&agent,"owner","work",EffortLevel::default()));
        tokio::pin!(future);
        tokio::select! { _=&mut future=>panic!("blocked before enqueue"), _=tokio::time::sleep(Duration::from_millis(30))=>{} }
        assert!(!d.pending_reinject.lock().unwrap().contains_key(&tid), "input was built");
        c.cancel();drop(held);
        let result=timeout(Duration::from_secs(2),&mut future).await.unwrap();
        d._child.lock().await.kill().await.unwrap();
        assert!(matches!(result,Err(DispatchError::Cancelled(_))));
        assert!(d.pending_reinject.lock().unwrap().contains_key(&tid), "unsent input lost the fixed context");
        assert!(d.build_turn_input(&agent,&tid,"owner","next").0.contains("Fixed context refreshed after compaction"));
    }

    #[tokio::test]
    async fn turn_controls_cancel_during_start_waits_for_id_then_interrupts() {
        use std::os::unix::fs::PermissionsExt;
        let dir=tempfile::tempdir().unwrap(); let script=dir.path().join("fake-codex");
        std::fs::write(&script,r#"#!/usr/bin/python3
import sys,json,time,os
for line in sys.stdin:
    r=json.loads(line)
    with open(sys.argv[0]+'.requests','a') as f: f.write(json.dumps(r)+'\n')
    if 'id' not in r: continue
    m=r['method']; p=r.get('params',{})
    value={'thread':{'id':'thread-probe'}} if m.startswith('thread/') else {}
    if m=='turn/start':
        while not os.path.exists(sys.argv[0]+'.release'): time.sleep(.005)
        value={'turn':{'id':'late-start-id'}}
    print(json.dumps({'id':r['id'],'result':value}),flush=True)
    if m=='turn/interrupt':
        print(json.dumps({'method':'turn/completed','params':{'threadId':p['threadId'],'turn':{'id':p['turnId'],'status':'interrupted'}}}),flush=True)
"#).unwrap();
        std::fs::set_permissions(&script,std::fs::Permissions::from_mode(0o755)).unwrap();
        let d=CodexAppServerDispatcher::new(&script).await.unwrap();
        let agent=LoadedAgent {
            handle:crate::agents::AgentHandle { name:"probe".into(),repo_path:dir.path().into() },
            boundary:Default::default(),persistent_session:false,routing:Default::default(),thread_id:0,
        };
        let c=crate::bot::turn_control::Control::new(); let stop=c.clone();
        let log=script.with_file_name("fake-codex.requests");
        let release=script.with_file_name("fake-codex.release");
        let stopper=tokio::spawn(async move {
            timeout(Duration::from_secs(3),async {
                while !std::fs::read_to_string(&log).unwrap_or_default().contains("turn/start") {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }).await.unwrap();
            stop.cancel();
            tokio::time::sleep(Duration::from_millis(20)).await;
            std::fs::write(release,"").unwrap();
        });
        let result=crate::bot::turn_control::CURRENT.scope(c,
            timeout(Duration::from_secs(15),d.dispatch_streaming(&agent,"owner","work",EffortLevel::default()))).await;
        stopper.await.unwrap();
        d._child.lock().await.kill().await.unwrap();
        assert!(matches!(result,Ok(Err(DispatchError::Cancelled(_)))),"cancelled start must obtain the late ID and stop it");
        let requests=std::fs::read_to_string(script.with_file_name("fake-codex.requests")).unwrap();
        let stop:Value=requests.lines().map(|l|serde_json::from_str::<Value>(l).unwrap()).find(|r|r["method"]=="turn/interrupt").expect("late ID must be used for actual interruption");
        assert_eq!(stop["params"],json!({"threadId":"thread-probe","turnId":"late-start-id"}));
        assert!(d.check_turn_control("next","probe").await.is_ok());
        assert!(d.pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn same_agent_from_two_topics_waits_without_overwriting_first_turn() {
        use std::os::unix::fs::PermissionsExt;
        let dir=tempfile::tempdir().unwrap(); let script=dir.path().join("fake-codex");
        std::fs::write(&script,r#"#!/usr/bin/python3
import sys,json
n=0
for line in sys.stdin:
 r=json.loads(line)
 if 'id' not in r: continue
 m=r['method'];p=r.get('params',{})
 value={'thread':{'id':'shared-thread'}} if m.startswith('thread/') else {}
 if m=='turn/start':
  n+=1;value={'turn':{'id':f'turn-{n}'}}
  with open(sys.argv[0]+'.starts','a') as f:f.write(str(n)+'\n')
 print(json.dumps({'id':r['id'],'result':value}),flush=True)
"#).unwrap();
        std::fs::set_permissions(&script,std::fs::Permissions::from_mode(0o755)).unwrap();
        let d=CodexAppServerDispatcher::new(&script).await.unwrap();
        let agent=LoadedAgent {
            handle:crate::agents::AgentHandle {name:"supervisor".into(),repo_path:dir.path().into()},
            boundary:Default::default(),persistent_session:false,routing:Default::default(),thread_id:2,
        };
        let first=d.dispatch_streaming(&agent,"owner","from General",EffortLevel::default()).await.unwrap();
        let second=d.dispatch_streaming(&agent,"owner","from topic 2",EffortLevel::default());
        tokio::pin!(second);
        let waited=tokio::select! { r=&mut second=>{drop(r);false}, _=tokio::time::sleep(Duration::from_millis(80))=>true };
        if !waited {d._child.lock().await.kill().await.unwrap();}
        assert!(waited,"a second topic must not replace the first turn's channels");
        assert_eq!(std::fs::read_to_string(script.with_file_name("fake-codex.starts")).unwrap(),"1\n");
        assert_eq!(d.active_message_items.lock().await.get("shared-thread").unwrap().turn_id.as_deref(),Some("turn-1"));
        assert!(timeout(Duration::from_millis(100), d.reset_session(&agent)).await.unwrap().is_err(),
            "maintenance must skip a busy conversation promptly");
        assert_eq!(d.threads.lock().await.get("supervisor").map(String::as_str),Some("shared-thread"));
        // Cancelling a queued input must not interrupt the running input.
        let cancelled = crate::bot::turn_control::Control::new();
        cancelled.cancel();
        let rejected = crate::bot::turn_control::CURRENT.scope(cancelled,
            d.dispatch_streaming(&agent,"owner","cancelled queued input",EffortLevel::default())).await;
        assert!(matches!(rejected,Err(DispatchError::Cancelled(_))));
        assert_eq!(std::fs::read_to_string(script.with_file_name("fake-codex.starts")).unwrap(),"1\n");
        let other=timeout(Duration::from_millis(100),d.lock_conversation("other-agent")).await.unwrap().unwrap();
        drop(other);
        CodexAppServerDispatcher::route_notification(&d.active_turns,&d.active_commentary,&d.active_message_items,&d.active_phases,&d.active_reasoning,&d.thread_tokens,
            "turn/completed",&json!({"threadId":"shared-thread","turn":{"id":"turn-1","status":"completed"}})).await;
        first.completion.await.unwrap().unwrap();
        let second=timeout(Duration::from_secs(2),&mut second).await.unwrap().unwrap();
        assert_eq!(d.active_message_items.lock().await.get("shared-thread").unwrap().turn_id.as_deref(),Some("turn-2"));
        CodexAppServerDispatcher::route_notification(&d.active_turns,&d.active_commentary,&d.active_message_items,&d.active_phases,&d.active_reasoning,&d.thread_tokens,
            "turn/completed",&json!({"threadId":"shared-thread","turn":{"id":"turn-2","status":"completed"}})).await;
        second.completion.await.unwrap().unwrap();
        d._child.lock().await.kill().await.unwrap();
    }

    // ---- codex's own reviewer answers permission requests -------------------

    #[test]
    fn the_reviewer_is_codex_itself_unless_a_person_is_asked_for() {
        assert_eq!(approvals_reviewer_from(None), "auto_review");
        assert_eq!(approvals_reviewer_from(Some("")), "auto_review");
        assert_eq!(approvals_reviewer_from(Some("nobody")), "auto_review");
        assert_eq!(approvals_reviewer_from(Some(" User ")), "user");
        let src = include_str!("codex_app_server.rs").split("#[cfg(test)]").next().unwrap();
        let call = ["approvals_reviewer: approvals_reviewer_", "from(std::env::var(\"CODEX_APPROVALS_REVIEWER\")"].concat();
        assert!(
            src.lines().filter(|l| !l.trim_start().starts_with("//")).any(|l| l.contains(&call)),
            "the dispatcher is built with the environment's choice"
        );
    }

    /// Both ways a turn starts name the reviewer: a resumed thread keeps
    /// whoever it was started with otherwise.
    #[tokio::test]
    async fn every_turn_names_the_reviewer() {
        use std::os::unix::fs::PermissionsExt;
        for mode in ["conversation", "scheduled"] {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("fake-codex");
            std::fs::write(&script, r#"#!/usr/bin/python3
import sys,json
log=sys.argv[0]+'.requests'
for line in sys.stdin:
    r=json.loads(line)
    with open(log,'a') as f: f.write(json.dumps(r)+'\n')
    if 'id' not in r: continue
    m=r['method']; value={}
    if m.startswith('thread/'): value={'thread':{'id':'t'}}
    if m=='turn/start': value={'turn':{'id':'u'}}
    print(json.dumps({'id':r['id'],'result':value}),flush=True)
    if m=='turn/start':
        print(json.dumps({'method':'item/agentMessage/delta','params':{'threadId':'t','turnId':'u','itemId':'a','delta':'done'}}),flush=True)
        print(json.dumps({'method':'turn/completed','params':{'threadId':'t','turn':{'id':'u','status':'completed'}}}),flush=True)
"#).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let d = CodexAppServerDispatcher::new(&script).await.unwrap();
            let agent = LoadedAgent {
                handle: crate::agents::AgentHandle { name: "probe".into(), repo_path: dir.path().into() },
                boundary: Default::default(), persistent_session: false, routing: Default::default(), thread_id: 0,
            };
            let reply = timeout(Duration::from_secs(5), async {
                if mode == "scheduled" { d.dispatch_ephemeral(&agent, "owner", "work", EffortLevel::default()).await }
                else { d.dispatch(&agent, "owner", "work").await }
            }).await.unwrap().unwrap();
            assert_eq!(reply.text, "done");
            let log = std::fs::read_to_string(script.with_file_name("fake-codex.requests")).unwrap();
            let start: Value = log.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|r| r["method"] == "turn/start").unwrap();
            assert_eq!(start["params"]["approvalsReviewer"], d.approvals_reviewer, "{mode}");
            assert_eq!(d.approvals_reviewer, approvals_reviewer_from(std::env::var("CODEX_APPROVALS_REVIEWER").ok().as_deref()));
            d._child.lock().await.kill().await.unwrap();
        }
    }

    /// Somebody once answered "never" for this agent: codex's reviewer would
    /// not know, so its requests still come to kage.
    #[tokio::test]
    async fn an_agent_with_a_stored_never_keeps_asking_kage() {
        struct Never;
        #[async_trait]
        impl ApprovalGate for Never {
            async fn check_and_approve(&self, _req: ToolRequest) -> Decision { Decision::DenyOnce }
            async fn has_denials(&self, agent: &str, vendor: &str) -> bool { agent == "held" && vendor == "codex" }
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-codex");
        let d = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&script, "#!/usr/bin/python3\nimport sys,json\nfor l in sys.stdin:\n    r=json.loads(l)\n    if 'id' in r: print(json.dumps({'id':r['id'],'result':{}}),flush=True)\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            CodexAppServerDispatcher::new(&script).await.unwrap()
        };
        assert_eq!(d.reviewer_for("held").await, d.approvals_reviewer, "no gate yet");
        d.set_approval_gate(Arc::new(Never)).await;
        assert_eq!(d.reviewer_for("held").await, "user");
        assert_eq!(d.reviewer_for("other").await, d.approvals_reviewer);
        d._child.lock().await.kill().await.unwrap();
    }

    /// A thread that does not name its sandbox takes the process default, which
    /// is none at all — and then nothing is left for anyone to review. True for
    /// a thread taken up again after a restart just as for a new one.
    #[tokio::test]
    async fn every_thread_is_sandboxed_including_a_resumed_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-codex");
        std::fs::write(&script, r#"#!/usr/bin/python3
import sys,json
log=sys.argv[0]+'.requests'
for line in sys.stdin:
    r=json.loads(line)
    with open(log,'a') as f: f.write(json.dumps(r)+'\n')
    if 'id' not in r: continue
    m=r['method']; value={}; t=r.get('params',{}).get('threadId','t')
    if m.startswith('thread/'): value={'thread':{'id':'t'}}
    if m=='turn/start': value={'turn':{'id':'u'}}
    print(json.dumps({'id':r['id'],'result':value}),flush=True)
    if m=='turn/start':
        print(json.dumps({'method':'item/agentMessage/delta','params':{'threadId':t,'turnId':'u','itemId':'a','delta':'done'}}),flush=True)
        print(json.dumps({'method':'turn/completed','params':{'threadId':t,'turn':{'id':'u','status':'completed'}}}),flush=True)
"#).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let threads = dir.path().join("threads");
        let agent = |name: &str| LoadedAgent {
            handle: crate::agents::AgentHandle { name: name.into(), repo_path: dir.path().into() },
            boundary: Default::default(), persistent_session: true, routing: Default::default(), thread_id: 0,
        };
        let d = CodexAppServerDispatcher::new(&script).await.unwrap().with_threads_persist_dir(threads.clone());
        std::fs::write(threads.join("before.txt"), "kept-thread").unwrap();
        timeout(Duration::from_secs(10), async {
            d.dispatch(&agent("before"), "owner", "go on").await.unwrap();
            d.dispatch(&agent("fresh"), "owner", "hello").await.unwrap();
            d.dispatch_ephemeral(&agent("fresh"), "owner", "nightly", EffortLevel::default()).await.unwrap();
        }).await.unwrap();
        let log = std::fs::read_to_string(script.with_file_name("fake-codex.requests")).unwrap();
        let opened: Vec<Value> = log.lines().map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|r| matches!(r["method"].as_str(), Some("thread/start" | "thread/resume"))).collect();
        let methods: Vec<&str> = opened.iter().map(|r| r["method"].as_str().unwrap()).collect();
        assert_eq!(methods, ["thread/resume", "thread/start", "thread/start"]);
        assert_eq!(opened[0]["params"]["threadId"], "kept-thread");
        for r in &opened {
            assert_eq!(r["params"]["sandbox"], "workspace-write", "{r}");
            assert_eq!(r["params"]["approvalPolicy"], "on-request", "{r}");
        }
        d._child.lock().await.kill().await.unwrap();
    }

    /// Feeds events of one turn through the reader and returns what the
    /// waiting side receives.
    async fn after_events(events: &[(&str, Value)]) -> Vec<Result<String, DispatchError>> {
        let active: ActiveTurns = Arc::new(Mutex::new(HashMap::new()));
        let (tx, mut rx) = mpsc::channel(16);
        active.lock().await.insert("t".into(), tx);
        let items: ActiveMessageItems = Arc::new(Mutex::new(HashMap::new()));
        items.lock().await.insert("t".into(), ThreadMessageItems { turn_id: Some("u".into()), ..Default::default() });
        for (method, params) in events {
            CodexAppServerDispatcher::route_notification(&active, &Arc::new(Mutex::new(HashMap::new())), &items,
                &Arc::new(Mutex::new(HashMap::new())), &Arc::new(Mutex::new(HashMap::new())), &Arc::new(std::sync::Mutex::new(HashMap::new())),
                method, params).await;
        }
        let mut got = Vec::new();
        while let Ok(Some(item)) = timeout(Duration::from_millis(200), rx.recv()).await { got.push(item); }
        assert!(!active.lock().await.contains_key("t") || !events.iter().any(|(m, _)| *m == "turn/completed"));
        got
    }
    fn reviewed(status: &str, action: Value) -> (&'static str, Value) {
        ("item/autoApprovalReview/completed", json!({"threadId":"t","turnId":"u","reviewId":"r","startedAtMs":1,"completedAtMs":2,
            "decisionSource":"autoReview","action":action,
            "review":{"status":status,"riskLevel":"critical","userAuthorization":"low","rationale":"not asked for"}}))
    }
    fn command(c: &str) -> Value { json!({"type":"command","command":c,"cwd":"/x","source":"unifiedExec"}) }
    fn ended(status: &str) -> (&'static str, Value) {
        ("turn/completed", json!({"threadId":"t","turn":{"id":"u","status":status}}))
    }

    /// codex stops a turn after a few refusals in a row and sends nothing but
    /// "interrupted": without a word from kage that is a turn with no answer.
    #[tokio::test]
    async fn a_turn_the_reviewer_stopped_says_what_was_refused() {
        let got = after_events(&[
            reviewed("denied", command("/bin/bash -lc 'rm -rf /srv/photos'")),
            reviewed("approved", command("/bin/bash -lc 'ls'")),
            reviewed("denied", json!({"type":"networkAccess","host":"files.example","port":443,"protocol":"https","target":"files.example:443"})),
            ended("interrupted"),
        ]).await;
        let Some(Err(DispatchError::Backend { message, .. })) = got.last() else { panic!("{got:?}") };
        assert!(message.starts_with(REVIEW_STOPPED_PREFIX), "{message}");
        assert!(message.contains("執行 `rm`（風險極高）"), "{message}");
        assert!(message.contains("連到 files.example"), "{message}");
        assert!(!message.contains("`ls`"), "an approved action is not listed: {message}");
        assert!(!message.contains("not asked for"), "the reviewer's reason is prose in any language: {message}");
    }

    /// Every place that shows the error cuts it somewhere; the tightest keeps
    /// 300 characters. What to do about it has to survive that.
    #[tokio::test]
    async fn the_stopped_turn_message_survives_the_tightest_cut() {
        let long = |n: usize| reviewed("denied", json!({"type":"networkAccess","host":format!("srv-{n}.{}", "x".repeat(300))}));
        let got = after_events(&[long(1), long(2), long(3), long(4), long(5), ended("interrupted")]).await;
        let Some(Err(e)) = got.last() else { panic!("{got:?}") };
        let shown = e.to_string();
        assert!(shown.chars().count() <= 300, "{} chars: {shown}", shown.chars().count());
        assert!(shown.contains("明講同意") && shown.ends_with("還是會擋。"), "{shown}");
        for n in [3, 4, 5] { assert!(shown.contains(&format!("srv-{n}.")), "the last ones stopped it: {shown}"); }
        assert!(!shown.contains("srv-1.") && shown.contains("之前還有 2 個"), "{shown}");
    }

    #[tokio::test]
    async fn other_ways_a_turn_ends_stay_as_they_were() {
        // Refused something, found another way, finished: the agent tells it itself.
        let denied = || reviewed("denied", command("/bin/bash -lc 'rm -rf /srv/photos'"));
        assert!(after_events(&[denied(), ended("completed")]).await.is_empty());
        // Interrupted with nothing refused: somebody pressed stop.
        assert!(after_events(&[ended("interrupted")]).await.is_empty());
        // A review that timed out is not a refusal.
        assert!(after_events(&[reviewed("timedOut", command("ls")), ended("interrupted")]).await.is_empty());
    }

    /// Enough to ask about, and nothing that was handed to it.
    #[test]
    fn a_reviewed_action_is_named_without_what_it_was_given() {
        let sh = |inner: &str| reviewed_action(&command(&format!("/bin/bash -lc '{inner}'")));
        assert_eq!(sh("rm -rf /srv/photos"), "執行 `rm`");
        assert_eq!(sh("git push origin main"), "執行 `git push`");
        assert_eq!(sh("bash scripts/job.sh night-1 python3 run.py"), "執行 `bash scripts/job.sh`");
        assert_eq!(sh("XDG_RUNTIME_DIR=/run/user/1000 systemctl --user stop demo"), "執行 `systemctl`");
        assert_eq!(reviewed_action(&command("/usr/bin/plain --flag")), "執行 `plain`");
        assert_eq!(reviewed_action(&json!({"type":"execve","argv":["rm","-rf","x"],"program":"/bin/rm","cwd":"/","source":"shell"})), "執行 `rm`");
        assert_eq!(reviewed_action(&json!({"type":"applyPatch","files":["/a/b","/c"],"cwd":"/"})), "改 2 個檔案");
        assert_eq!(reviewed_action(&json!({"type":"networkAccess","host":"files.example","port":443,"protocol":"https","target":"files.example:443"})), "連到 files.example");
        assert_eq!(reviewed_action(&json!({"type":"mcpToolCall","server":"mail","toolName":"send"})), "用 mail 的 send");
        assert_eq!(reviewed_action(&json!({"type":"somethingNew"})), "somethingNew");
        let long = reviewed_action(&json!({"type":"networkAccess","host":"字".repeat(500)}));
        assert!(long.chars().count() == 46 && long.ends_with('…'), "{long}");
        for given in [
            command(concat!("/bin/bash -lc \"curl -H 'Authorization: Bearer hunter2' https://bob", ":hunter2@api.example/?sig=hunter2\"")),
            command(concat!("curl --user=bob", ":hunter2 https://api.example")),
            command("API_TOKEN=hunter2 python3 run.py"),
            command("API_TOKEN=\"first hunter2 last\" python3 run.py"),
            command("API_TOKEN='first hunter2 last' python3 run.py"),
            command("API_TOKEN=\"abc/hunter2 extra\" curl https://api.example"),
            command("API_TOKEN=abc\\ hunter2 curl https://api.example"),
            command("API_TOKEN=$(cat hunter2 x) curl https://api.example"),
            command("API_TOKEN=`cat hunter2 x` curl https://api.example"),
            command("API_TOKEN=abc/hunter2 git push"),
            command("git -c http.extraHeader='Authorization: hunter2' push"),
            command("hunter2=1"),
            json!({"type":"execve","argv":["backup","--password","blue hunter2"],"program":"/opt/backup","cwd":"/","source":"shell"}),
            json!({"type":"writeStdin","stdin":"hunter2\n","processId":"7","approvalId":"a","cwd":"/"}),
            json!({"type":"applyPatch","files":["/srv/first-hunter2.md"],"cwd":"/"}),
        ] {
            let shown = reviewed_action(&given);
            assert!(!shown.contains("hunter2") && !shown.contains("first") && shown.chars().count() > 3, "{given} → {shown}");
        }
    }
}
