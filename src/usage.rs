
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use serde_json::{Value, json};

use crate::audit::{AuditEvent, AuditSink, EventType};

/// Only numeric billing fields are allowed into the audit. The CLI also
/// includes provider settings and identifiers which we do not need.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all(deserialize = "camelCase"))]
pub struct ModelUsage {
    pub input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(rename(deserialize = "cacheCreationEphemeral5mInputTokens"))]
    pub cache_creation_5m_input_tokens: Option<u64>,
    #[serde(rename(deserialize = "cacheCreationEphemeral1hInputTokens"))]
    pub cache_creation_1h_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    #[serde(rename(deserialize = "costUSD"))]
    pub cost_usd: Option<f64>,
}

impl ModelUsage {
    fn accumulate(&mut self, next: Self) {
        fn add(left: &mut Option<u64>, right: Option<u64>) {
            *left = left.zip(right).and_then(|(a, b)| a.checked_add(b));
        }
        add(&mut self.input_tokens, next.input_tokens);
        add(
            &mut self.cache_read_input_tokens,
            next.cache_read_input_tokens,
        );
        add(
            &mut self.cache_creation_input_tokens,
            next.cache_creation_input_tokens,
        );
        add(
            &mut self.cache_creation_5m_input_tokens,
            next.cache_creation_5m_input_tokens,
        );
        add(
            &mut self.cache_creation_1h_input_tokens,
            next.cache_creation_1h_input_tokens,
        );
        add(&mut self.output_tokens, next.output_tokens);
        self.cost_usd = self.cost_usd.zip(next.cost_usd).map(|(a, b)| a + b);
    }
}

/// Claude emits one incremental model map per result, including for empty
/// task notifications. The session-wide modelUsage and total_cost_usd may
/// include earlier invocations even though the usage object is per call.
#[derive(Default)]
pub(crate) struct ClaudeTurn {
    models: BTreeMap<String, ModelUsage>,
    incomplete: bool,
    last_index: Option<u64>,
}

impl ClaudeTurn {
    pub fn has_details(&self) -> bool {
        !self.models.is_empty()
    }

    pub fn observe(&mut self, index: Option<u64>, models: Option<&Value>) {
        if let Some(i) = index {
            if self.last_index.is_some_and(|last| i <= last) {
                return;
            }
            if self
                .last_index
                .is_some_and(|last| last.checked_add(1) != Some(i))
            {
                self.incomplete = true;
            }
            self.last_index = Some(i);
        }
        let Some(map) = models.and_then(Value::as_object) else {
            self.incomplete = true;
            return;
        };
        for (name, value) in map {
            let Ok(part) = serde_json::from_value::<ModelUsage>(value.clone()) else {
                self.incomplete = true;
                continue;
            };
            match self.models.get_mut(name) {
                Some(m) => m.accumulate(part),
                None => {
                    self.models.insert(name.clone(), part);
                }
            }
        }
    }

    pub fn finish(self, mut turn: TurnUsage, resumed: bool) -> TurnUsage {
        if self.incomplete || self.models.is_empty() {
            if resumed {
                turn.cost_usd = None;
                turn.model = None;
                turn.note = Some("續聊缺少完整的本輪模型明細，不採用累計費用與模型");
            }
            return turn;
        }
        let sum = |f: fn(&ModelUsage) -> Option<u64>| {
            self.models
                .values()
                .try_fold(0u64, |s, m| s.checked_add(f(m)?))
        };
        let t = &mut turn.tokens;
        let writes = sum(|m| m.cache_creation_input_tokens);
        if let Some(input) = sum(|m| m.input_tokens)
            .zip(writes)
            .and_then(|(i, w)| i.checked_add(w))
        {
            t.input = Some(input);
            let same_write_count = writes == t.cache_creation;
            t.cache_creation = writes;
            t.cache_5m = sum(|m| m.cache_creation_5m_input_tokens).or(if same_write_count {
                t.cache_5m
            } else {
                None
            });
            t.cache_1h = sum(|m| m.cache_creation_1h_input_tokens).or(if same_write_count {
                t.cache_1h
            } else {
                None
            });
        }
        t.output = sum(|m| m.output_tokens).or(t.output);
        t.cached_input = sum(|m| m.cache_read_input_tokens).or(t.cached_input);
        turn.cost_usd = self
            .models
            .values()
            .map(|m| m.cost_usd)
            .sum::<Option<f64>>()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .or(if resumed { None } else { turn.cost_usd });
        if turn.cost_usd.is_none() {
            turn.note = Some("本輪費用明細不完整");
        }
        turn.model = self
            .models
            .iter()
            .max_by_key(|(_, m)| m.output_tokens.unwrap_or(0))
            .map(|(k, _)| k.clone());
        t.model_usage = Some(self.models);
        turn
    }
}

/// Token counts as reported by the vendor. Every field is optional because
/// every vendor reports a different subset.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tokens {
    /// Fresh (non-cached) input tokens.
    pub input: Option<u64>,
    /// Input tokens served from the prompt cache.
    pub cached_input: Option<u64>,
    /// Output tokens (including reasoning, when the vendor folds it in).
    pub output: Option<u64>,
    /// The vendor's own total, when it reports one.
    pub total: Option<u64>,
    /// Cache writes are a subset of input, never added twice.
    pub cache_creation: Option<u64>,
    pub cache_5m: Option<u64>,
    pub cache_1h: Option<u64>,
    /// Per-model components of this turn, never session snapshots.
    pub model_usage: Option<BTreeMap<String, ModelUsage>>,
}

impl Tokens {
    /// True when the vendor reported nothing at all.
    pub fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.cached_input.is_none()
            && self.output.is_none()
            && self.total.is_none()
    }
}

/// One model turn's usage.
#[derive(Debug, Clone)]
pub struct TurnUsage {
    /// Agent that ran the turn.
    pub agent: String,
    /// [`crate::bot::vendor::Vendor::key`] of the backend.
    pub vendor: &'static str,
    /// Model that answered, when known.
    pub model: Option<String>,
    /// Token counts.
    pub tokens: Tokens,
    /// Client-side cost estimate in USD (claude only).
    pub cost_usd: Option<f64>,
    /// Wall-clock seconds from spawn / turn start to the final event.
    pub secs: f64,
    /// Tracking number of the turn (`t2-m123`, `c553-10270244`), captured
    /// at dispatch time — the final event is often handled on a spawned task
    /// where the task-local number no longer exists.
    pub trace: Option<String>,
    /// Why token fields are null although the vendor normally reports them.
    pub note: Option<&'static str>,
}

/// Build the audit event for one turn. Pure, so the shape is testable
/// without the global sink.
pub fn event_for(u: &TurnUsage) -> AuditEvent {
    let mut ev = AuditEvent::now(
        EventType::Usage,
        json!({
            "kind": "usage",
            "usage_version": 2,
            "cache_creation_input_tokens": u.tokens.cache_creation,
            "cache_creation_5m_input_tokens": u.tokens.cache_5m,
            "cache_creation_1h_input_tokens": u.tokens.cache_1h,
            "model_usage": u.tokens.model_usage,
            "vendor": u.vendor,
            "model": u.model,
            "input_tokens": u.tokens.input,
            "cached_input_tokens": u.tokens.cached_input,
            "output_tokens": u.tokens.output,
            "total_tokens": u.tokens.total,
            "cost_usd": u.cost_usd,
            "secs": (u.secs * 10.0).round() / 10.0,
            "trace": u.trace,
            "note": u.note,
        }),
    );
    ev.agent = Some(u.agent.clone());
    ev
}

fn sink() -> &'static OnceLock<Arc<dyn AuditSink>> {
    static SINK: OnceLock<Arc<dyn AuditSink>> = OnceLock::new();
    &SINK
}

/// Install the audit sink. Called once from `main`; later calls are ignored
/// and return `false`.
pub fn install(audit: Arc<dyn AuditSink>) -> bool {
    sink().set(audit).is_ok()
}

/// Append one usage line. Never fails the turn: a usage line that cannot be
/// written is logged and dropped.
pub fn record(u: TurnUsage) {
    #[cfg(test)]
    let Some(u) = test_capture::keep(u) else {
        return;
    };
    let Some(s) = sink().get() else { return };
    if let Err(e) = s.append(&event_for(&u)) {
        tracing::warn!(target: "kage::usage", agent = %u.agent, error = %e, "usage line not written");
    }
}

/// Tests collect what the current thread records, so a test can drive a real
/// call site and read the usage line it wrote without the process-wide sink.
#[cfg(test)]
pub(crate) mod test_capture {
    use super::TurnUsage;
    use std::cell::RefCell;

    thread_local! {
        static SEEN: RefCell<Option<Vec<TurnUsage>>> = const { RefCell::new(None) };
    }

    /// Collects until dropped.
    pub(crate) struct Capture;

    impl Capture {
        /// Everything recorded on this thread since [`start`].
        pub(crate) fn seen(&self) -> Vec<TurnUsage> {
            SEEN.with(|s| s.borrow().clone().unwrap_or_default())
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            SEEN.with(|s| *s.borrow_mut() = None);
        }
    }

    pub(crate) fn start() -> Capture {
        SEEN.with(|s| *s.borrow_mut() = Some(Vec::new()));
        Capture
    }

    /// `None` when a capture took the line; otherwise the line, untouched.
    pub(super) fn keep(u: TurnUsage) -> Option<TurnUsage> {
        SEEN.with(|s| match s.borrow_mut().as_mut() {
            Some(seen) => {
                seen.push(u);
                None
            }
            None => Some(u),
        })
    }
}

/// The current turn's tracking number as text, for capturing before a spawn.
pub fn current_trace() -> Option<String> {
    crate::trace::current().map(|t| t.to_string())
}

// ---------------------------------------------------------------------------
// Vendor parsers
// ---------------------------------------------------------------------------

fn u(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(|x| x.as_u64())
}

/// claude stream-json `result` line → `usage` object.
///
/// `input_tokens` is the uncached part; cache reads and cache writes are
/// reported separately. kage keeps cache *writes* inside `input` (they are
/// billed as input) and cache *reads* as `cached_input`.
pub fn from_claude_usage(usage: &Value) -> Tokens {
    let input = u(usage, "input_tokens");
    let split = &usage["cache_creation"];
    let cache_5m = u(split, "ephemeral_5m_input_tokens");
    let cache_1h = u(split, "ephemeral_1h_input_tokens");
    let cache_write =
        u(usage, "cache_creation_input_tokens").or_else(|| cache_5m?.checked_add(cache_1h?));
    let input = match (input, cache_write) {
        (None, None) => None,
        (a, b) => a.unwrap_or(0).checked_add(b.unwrap_or(0)),
    };
    Tokens {
        input,
        cached_input: u(usage, "cache_read_input_tokens"),
        output: u(usage, "output_tokens"),
        total: None,
        cache_creation: cache_write,
        cache_5m,
        cache_1h,
        model_usage: None,
    }
}

/// `codex exec` prints `tokens used` followed by the number (with thousands
/// separators) on the next line of stderr. Only the total is available.
pub fn from_codex_exec_stderr(stderr: &str) -> Tokens {
    let mut lines = stderr.lines();
    let mut total = None;
    while let Some(line) = lines.next() {
        if line.trim() == "tokens used" {
            if let Some(n) = lines.next() {
                let digits: String = n.trim().chars().filter(|c| *c != ',').collect();
                if let Ok(v) = digits.parse::<u64>() {
                    total = Some(v);
                }
            }
        }
    }
    Tokens {
        total,
        ..Tokens::default()
    }
}

/// gemini `--output-format json` → `stats.models.*.tokens`, summed over every
/// model the call used (a router model plus the main generator).
pub fn from_gemini_stats(stats: &Value) -> Tokens {
    let Some(models) = stats.get("models").and_then(|m| m.as_object()) else {
        return Tokens::default();
    };
    let mut t = Tokens::default();
    fn add(slot: &mut Option<u64>, v: Option<u64>) {
        if let Some(v) = v {
            *slot = Some(slot.unwrap_or(0) + v);
        }
    }
    for m in models.values() {
        let Some(tok) = m.get("tokens") else { continue };
        // `prompt` includes the cached part; keep `input` fresh-only.
        let cached = u(tok, "cached");
        add(
            &mut t.input,
            u(tok, "prompt").map(|p| p.saturating_sub(cached.unwrap_or(0))),
        );
        add(&mut t.cached_input, u(tok, "cached"));
        add(&mut t.output, u(tok, "candidates"));
        add(&mut t.total, u(tok, "total"));
    }
    t
}

/// codex app-server `TokenUsageBreakdown` (`tokenUsage.total`).
///
/// codex's `inputTokens` **includes** the cached part; [`Tokens::input`] is
/// the fresh part only, so the cache is subtracted here.
pub fn from_codex_breakdown(b: &Value) -> Tokens {
    let cached = u(b, "cachedInputTokens");
    Tokens {
        input: u(b, "inputTokens").map(|i| i.saturating_sub(cached.unwrap_or(0))),
        cached_input: cached,
        output: u(b, "outputTokens"),
        total: u(b, "totalTokens"),
        ..Tokens::default()
    }
}

fn minus(after: Option<u64>, before: Option<u64>) -> Option<u64> {
    after.map(|a| a.saturating_sub(before.unwrap_or(0)))
}

/// Per-turn usage from two cumulative snapshots.
pub fn delta(after: &Tokens, before: &Tokens) -> Tokens {
    Tokens {
        input: minus(after.input, before.input),
        cached_input: minus(after.cached_input, before.cached_input),
        output: minus(after.output, before.output),
        total: minus(after.total, before.total),
        ..Tokens::default()
    }
}

// ---------------------------------------------------------------------------
// codex app-server: the turn ends on the shared JSON-RPC reader, not in the
// function that started it, and `tokenUsage.total` is cumulative per thread.
// So the dispatcher marks the start, the reader notes every cumulative total,
// and `turn/completed` closes the books with the difference.
// ---------------------------------------------------------------------------

struct OpenTurn {
    agent: String,
    model: Option<String>,
    baseline: Option<Tokens>,
    latest: Option<Tokens>,
    turn_id: Option<String>,
    invalid: bool,
    rerouted: bool,
    started: Instant,
    trace: Option<String>,
}

#[derive(Default)]
struct CodexBook {
    models: HashMap<String, String>,
    /// threadId → latest cumulative total.
    totals: HashMap<String, Tokens>,
    /// threadId → turn in flight.
    open: HashMap<String, OpenTurn>,
}

fn book() -> &'static Mutex<CodexBook> {
    static BOOK: OnceLock<Mutex<CodexBook>> = OnceLock::new();
    BOOK.get_or_init(|| Mutex::new(CodexBook::default()))
}

/// Recover an exact per-call baseline only from complete, consistent counters.
fn checked_usage(v: &Value) -> Option<Tokens> {
    let t = from_codex_breakdown(v);
    let input = u(v, "inputTokens")?;
    if input < t.cached_input? || input.checked_add(t.output?)? != t.total? {
        return None;
    }
    Some(t)
}

fn advances(after: &Tokens, before: &Tokens) -> bool {
    after.input >= before.input
        && after.cached_input >= before.cached_input
        && after.output >= before.output
        && after.total >= before.total
}

/// Prefer the server's selected model over a configured alias.
pub fn codex_thread_model(thread_id: &str, response: &Value) {
    if let Ok(mut b) = book().lock() {
        b.models.remove(thread_id);
        if let Some(model) = response
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            b.models.insert(thread_id.to_string(), model.to_string());
        }
    }
}

pub fn codex_bind_turn(params: &Value) {
    let Some(tid) = params.get("threadId").and_then(Value::as_str) else {
        return;
    };
    let Some(id) = params
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    if let Ok(mut b) = book().lock() {
        if let Some(open) = b.open.get_mut(tid) {
            open.turn_id.get_or_insert_with(|| id.to_string());
        }
    }
}

pub fn codex_rerouted(params: &Value) {
    let Some(tid) = params.get("threadId").and_then(Value::as_str) else {
        return;
    };
    let Some(id) = params.get("turnId").and_then(Value::as_str) else {
        return;
    };
    let Some(model) = params.get("toModel").and_then(Value::as_str) else {
        return;
    };
    if let Ok(mut b) = book().lock() {
        if let Some(open) = b.open.get_mut(tid) {
            if open.turn_id.as_deref() == Some(id) {
                // No per-model price can be inferred for a mixed turn.
                open.model = open.latest.is_none().then(|| model.to_string());
                open.rerouted = true;
            }
        }
    }
}

/// Reader: tokenUsage.total is cumulative. On resume after a restart the
/// first matching update's last is ONE call, not a total for the turn.
pub fn codex_note_total(thread_id: &str, params: &Value) {
    let Ok(mut b) = book().lock() else { return };
    let id = params.get("turnId").and_then(Value::as_str);
    let total = params.pointer("/tokenUsage/total").and_then(checked_usage);
    let Some(open) = b.open.get_mut(thread_id) else {
        // Ignore late tagged notifications from an already finished turn.
        if let (None, Some(t)) = (id, total) {
            b.totals.insert(thread_id.to_string(), t);
        }
        return;
    };
    if open.turn_id.is_some() && open.turn_id.as_deref() != id {
        return;
    }
    let Some(now) = total else {
        open.invalid = true;
        return;
    };
    if open.latest.is_none()
        && open.baseline.is_none()
        && id.is_some()
        && id == open.turn_id.as_deref()
    {
        if let Some(last) = params.pointer("/tokenUsage/last").and_then(checked_usage) {
            if advances(&now, &last) {
                open.baseline = Some(delta(&now, &last));
            }
        }
    }
    if open
        .latest
        .as_ref()
        .or(open.baseline.as_ref())
        .is_some_and(|prev| !advances(&now, prev))
    {
        open.invalid = true;
    }
    open.latest = Some(now);
}

/// Dispatcher: `thread/start` just created `thread_id` — its usage starts at
/// zero, which is a known baseline.
pub fn codex_thread_fresh(thread_id: &str) {
    let zero = Tokens {
        input: Some(0),
        cached_input: Some(0),
        output: Some(0),
        total: Some(0),
        ..Tokens::default()
    };
    if let Ok(mut b) = book().lock() {
        b.totals.insert(thread_id.to_string(), zero);
    }
}

/// Dispatcher: a single-use thread is done — drop everything kept for it.
pub fn codex_thread_forget(thread_id: &str) {
    if let Ok(mut b) = book().lock() {
        b.totals.remove(thread_id);
        b.models.remove(thread_id);
        b.open.remove(thread_id);
    }
}

/// Dispatcher: a turn was just sent with `turn/start` on `thread_id`.
pub fn codex_turn_started(thread_id: &str, agent: &str, model: Option<String>) {
    if let Ok(mut b) = book().lock() {
        let baseline = b.totals.remove(thread_id);
        let model = b.models.get(thread_id).cloned().or(model);
        b.open.insert(
            thread_id.to_string(),
            OpenTurn {
                agent: agent.to_string(),
                model,
                baseline,
                latest: None,
                turn_id: None,
                invalid: false,
                rerouted: false,
                started: Instant::now(),
                trace: current_trace(),
            },
        );
    }
}

/// Dispatcher: `turn/start` could not be sent — forget the open turn.
pub fn codex_turn_abandoned(thread_id: &str) {
    if let Ok(mut b) = book().lock() {
        b.open.remove(thread_id);
    }
}

/// Reader: `turn/completed` on `thread_id`. Returns the usage it closed (for
/// tests) and records it.
pub fn codex_turn_completed(thread_id: &str) -> Option<TurnUsage> {
    let usage = {
        let mut b = book().lock().ok()?;
        let open = b.open.remove(thread_id)?;
        let (tokens, note) = match (open.latest, open.baseline) {
            _ if open.invalid => (
                Tokens::default(),
                Some("累計用量不完整或倒退，本輪無法核對"),
            ),
            (None, _) => (Tokens::default(), Some("本輪未收到用量更新")),
            (Some(now), base) => {
                let result = match base {
                    Some(base) => (
                        delta(&now, &base),
                        open.rerouted.then_some("本輪曾改派模型"),
                    ),
                    None => (
                        Tokens::default(),
                        Some("缺少可核對的累計起點，不計入歷史用量"),
                    ),
                };
                b.totals.insert(thread_id.to_string(), now);
                result
            }
        };
        TurnUsage {
            agent: open.agent,
            vendor: "codex",
            model: open.model,
            tokens,
            cost_usd: None,
            secs: open.started.elapsed().as_secs_f64(),
            trace: open.trace,
            note,
        }
    };
    record(usage.clone());
    Some(usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 呼叫點：沒有 install，record 全部是 no-op，整支功能等於不存在。
    #[test]
    fn main_installs_the_audit_sink() {
        let main = include_str!("main.rs");
        let code: String = main
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(code.contains(&["kage::usage::", "install(audit"].concat()));
    }

    #[test]
    fn event_has_kind_usage_agent_and_nulls_for_unreported() {
        let ev = event_for(&TurnUsage {
            agent: "總管".into(),
            vendor: "codex",
            model: Some("gpt-6.1-sol".into()),
            tokens: Tokens {
                total: Some(1234),
                ..Tokens::default()
            },
            cost_usd: None,
            secs: 12.345,
            trace: Some("c553-10270244".into()),
            note: None,
        });
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["event_type"], "usage");
        assert_eq!(v["agent"], "總管");
        assert_eq!(v["data"]["kind"], "usage");
        assert_eq!(v["data"]["vendor"], "codex");
        assert_eq!(v["data"]["total_tokens"], 1234);
        // Unreported is null, never 0 — 0 reads as "free".
        assert!(v["data"]["input_tokens"].is_null());
        assert!(v["data"]["cost_usd"].is_null());
        assert_eq!(v["data"]["secs"], 12.3);
        assert_eq!(v["data"]["trace"], "c553-10270244");
    }

    #[test]
    fn claude_usage_folds_cache_writes_into_input_and_keeps_reads_apart() {
        let t = from_claude_usage(&json!({
            "input_tokens": 10, "cache_creation_input_tokens": 200,
            "cache_read_input_tokens": 3000, "output_tokens": 40
        }));
        assert_eq!(t.input, Some(210));
        assert_eq!(t.cached_input, Some(3000));
        assert_eq!(t.output, Some(40));
        assert_eq!(t.total, None);
        assert!(from_claude_usage(&json!({})).is_empty());
    }

    #[test]
    fn codex_exec_total_is_read_from_stderr_with_separators() {
        let stderr = "OpenAI Codex v0.153.4\n--------\nmodel: gpt-6-astra\n--------\nhello\ntokens used\n2,660,298\n";
        assert_eq!(from_codex_exec_stderr(stderr).total, Some(2_660_298));
        assert!(from_codex_exec_stderr("no usage here").is_empty());
    }

    #[test]
    fn gemini_sums_every_model() {
        let t = from_gemini_stats(&json!({"models": {
            "router": {"tokens": {"prompt": 5, "candidates": 1, "total": 6, "cached": 0}},
            "main":   {"tokens": {"prompt": 100, "candidates": 20, "total": 120, "cached": 50}}
        }}));
        // prompt minus cached: (5-0) + (100-50).
        assert_eq!(t.input, Some(55));
        assert_eq!(t.output, Some(21));
        assert_eq!(t.total, Some(126));
        assert_eq!(t.cached_input, Some(50));
    }

    #[test]
    fn codex_turn_is_the_difference_of_cumulative_totals() {
        let tid = "test-thread-delta";
        codex_note_total(
            tid,
            &json!({"tokenUsage": {"total": {
            "inputTokens": 1000, "cachedInputTokens": 800, "outputTokens": 50, "totalTokens": 1050}}}),
        );
        codex_turn_started(tid, "總管", Some("gpt-6.1-sol".into()));
        codex_note_total(
            tid,
            &json!({"tokenUsage": {"total": {
            "inputTokens": 1600, "cachedInputTokens": 1300, "outputTokens": 90, "totalTokens": 1690}}}),
        );
        let u = codex_turn_completed(tid).expect("open turn closes");
        assert_eq!(u.agent, "總管");
        // input is fresh-only: (1600-1300) - (1000-800) = 100.
        assert_eq!(u.tokens.input, Some(100));
        assert_eq!(u.tokens.cached_input, Some(500));
        assert_eq!(u.tokens.output, Some(40));
        assert_eq!(u.tokens.total, Some(640));
        // Closing twice records nothing the second time.
        assert!(codex_turn_completed(tid).is_none());
    }

    #[test]
    fn a_resumed_thread_without_baseline_records_unknown_not_history() {
        let tid = "test-thread-resumed";
        codex_turn_started(tid, "總管", None);
        codex_note_total(
            tid,
            &json!({"tokenUsage": {"total": {
            "inputTokens": 10500, "cachedInputTokens": 0, "outputTokens": 0, "totalTokens": 10500}}}),
        );
        let u = codex_turn_completed(tid).expect("closes");
        assert!(
            u.tokens.is_empty(),
            "歷史 10000＋本輪 500 不能整包算進本輪：{:?}",
            u.tokens
        );
        assert!(u.note.is_some());
    }

    #[test]
    fn a_fresh_thread_counts_from_zero() {
        let tid = "test-thread-fresh";
        codex_thread_fresh(tid);
        codex_turn_started(tid, "總管", None);
        codex_note_total(
            tid,
            &json!({"tokenUsage": {"total": {
            "inputTokens": 900, "cachedInputTokens": 400, "outputTokens": 30, "totalTokens": 930}}}),
        );
        let u = codex_turn_completed(tid).expect("closes");
        assert_eq!(u.tokens.input, Some(500));
        assert_eq!(u.tokens.total, Some(930));
        assert!(u.note.is_none());
    }

    #[test]
    fn a_forgotten_thread_leaves_nothing_behind() {
        let tid = "test-thread-forget";
        codex_thread_fresh(tid);
        codex_turn_started(tid, "總管", None);
        codex_thread_forget(tid);
        // Read, release, then assert: a panic while holding the lock would
        // poison it for every other test in this module.
        let left = {
            let b = book().lock().unwrap();
            b.totals.contains_key(tid) || b.open.contains_key(tid)
        };
        assert!(!left, "單次 thread 的帳沒清乾淨");
    }

    #[test]
    fn an_abandoned_codex_turn_is_not_recorded() {
        let tid = "test-thread-abandoned";
        codex_turn_started(tid, "總管", None);
        codex_turn_abandoned(tid);
        assert!(codex_turn_completed(tid).is_none());
    }

    #[test]
    fn codex_turn_without_a_start_is_not_recorded() {
        assert!(codex_turn_completed("never-started").is_none());
    }

    #[test]
    fn usage_cache_write_is_itemized_inside_input() {
        let tokens = from_claude_usage(&json!({
            "input_tokens": 4, "cache_creation_input_tokens": 8,
            "cache_creation":{"ephemeral_5m_input_tokens":3,"ephemeral_1h_input_tokens":5}
        }));
        let usage = TurnUsage {
            agent: "demo".into(),
            vendor: "claude",
            tokens,
            model: None,
            cost_usd: None,
            secs: 0.,
            trace: None,
            note: None,
        };
        let event = serde_json::to_value(event_for(&usage)).unwrap();
        assert_eq!(event["data"]["input_tokens"], 12);
        assert_eq!(event["data"]["cache_creation_input_tokens"], 8);
        assert_eq!(event["data"]["cache_creation_5m_input_tokens"], 3);
        assert_eq!(event["data"]["cache_creation_1h_input_tokens"], 5);
    }

    #[test]
    fn usage_missing_update_is_unknown_even_with_a_baseline() {
        let tid = "usage-no-updates";
        codex_thread_fresh(tid);
        codex_turn_started(tid, "demo", None);
        let u = codex_turn_completed(tid).unwrap();
        assert!(u.tokens.is_empty());
        assert!(u.note.is_some());
    }

    fn sample_claude() -> TurnUsage {
        TurnUsage {
            agent: "example".into(),
            vendor: "claude",
            model: Some("prior".into()),
            tokens: from_claude_usage(&json!({"input_tokens":4,"cache_creation_input_tokens":6,
            "cache_read_input_tokens":50,"output_tokens":3})),
            cost_usd: Some(81.0),
            secs: 1.0,
            trace: None,
            note: None,
        }
    }

    #[test]
    fn usage_resume_uses_incremental_model_details_and_deduplicates_results() {
        let mut meter = ClaudeTurn::default();
        let first = json!({
            "current":{"inputTokens":4,"cacheCreationInputTokens":6,"cacheReadInputTokens":50,
                "cacheCreationEphemeral5mInputTokens":4,"cacheCreationEphemeral1hInputTokens":2,
                "outputTokens":6,"costUSD":0.5,"private":"never record"},
            "helper":{"inputTokens":1,"cacheCreationInputTokens":0,"cacheReadInputTokens":2,
                "cacheCreationEphemeral5mInputTokens":0,"cacheCreationEphemeral1hInputTokens":0,
                "outputTokens":1,"costUSD":0.25}
        });
        meter.observe(Some(0), Some(&first));
        meter.observe(Some(0), Some(&first));
        meter.observe(
            Some(1),
            Some(
                &json!({"current":{"inputTokens":2,"cacheCreationInputTokens":0,
            "cacheCreationEphemeral5mInputTokens":0,"cacheCreationEphemeral1hInputTokens":0,
            "cacheReadInputTokens":11,"outputTokens":2,"costUSD":0.125}}),
            ),
        );
        let u = meter.finish(sample_claude(), true);
        assert_eq!(u.model.as_deref(), Some("current"));
        assert_eq!(u.cost_usd, Some(0.875));
        assert_eq!(
            (u.tokens.input, u.tokens.cached_input, u.tokens.output),
            (Some(13), Some(63), Some(9))
        );
        assert_eq!(
            (
                u.tokens.cache_creation,
                u.tokens.cache_5m,
                u.tokens.cache_1h
            ),
            (Some(6), Some(4), Some(2))
        );
        let event = serde_json::to_value(event_for(&u)).unwrap();
        assert_eq!(event["data"]["model_usage"]["current"]["cost_usd"], 0.625);
        assert_eq!(event["data"]["model_usage"]["helper"]["output_tokens"], 1);
        assert!(!event.to_string().contains("never record"));
    }

    #[test]
    fn usage_no_cumulative_fallback_on_resume_or_partial_breakdown() {
        for part in [
            None,
            Some(json!({})),
            Some(json!({"new":{"outputTokens":3}})),
            Some(json!({"x":{"costUSD":"?"}})),
        ] {
            let mut meter = ClaudeTurn::default();
            meter.observe(None, part.as_ref());
            let u = meter.finish(sample_claude(), true);
            assert!(u.cost_usd.is_none() && u.note.is_some());
            assert_eq!(u.tokens.input, Some(10));
            assert_eq!(u.tokens.output, Some(3));
        }
        let mut meter = ClaudeTurn::default();
        meter.observe(Some(0), Some(&json!({"a":{"costUSD":0.0}})));
        meter.observe(Some(2), Some(&json!({"a":{"costUSD":1.0}})));
        assert_eq!(meter.finish(sample_claude(), true).cost_usd, None);
        let fresh = ClaudeTurn::default().finish(sample_claude(), false);
        assert_eq!(fresh.cost_usd, Some(81.0));
    }

    fn open_resumed(tid: &str) {
        codex_thread_model(tid, &json!({"model":"selected"}));
        codex_turn_started(tid, "demo", Some("alias".into()));
        codex_bind_turn(&json!({"threadId":tid,"turn":{"id":"right"}}));
    }

    fn update(which: &str, n: u64) -> Value {
        json!({"turnId":which,"tokenUsage":{"total":{"inputTokens":n,"cachedInputTokens":900,
            "outputTokens":90,"totalTokens":n+90},"last":{"inputTokens":100,"cachedInputTokens":50,
            "outputTokens":5,"totalTokens":105}}})
    }

    #[test]
    fn usage_codex_recovers_first_call_after_restart_but_never_history() {
        let tid = "resume-deltas";
        open_resumed(tid);
        codex_note_total(tid, &update("prior", 3000));
        codex_note_total(tid, &update("right", 1000));
        codex_note_total(tid, &update("right", 1000));
        codex_note_total(tid, &update("right", 1020));
        codex_note_total(tid, &update("prior", 8000));
        let u = codex_turn_completed(tid).unwrap();
        assert_eq!(u.model.as_deref(), Some("selected"));
        assert_eq!(
            (
                u.tokens.input,
                u.tokens.cached_input,
                u.tokens.output,
                u.tokens.total
            ),
            (Some(70), Some(50), Some(5), Some(125))
        );
        assert_eq!(u.cost_usd, None);
        codex_turn_started(tid, "demo", None);
        codex_note_total(tid, &update("second", 1050));
        assert_eq!(codex_turn_completed(tid).unwrap().tokens.total, Some(30));
        codex_thread_forget(tid);
    }

    #[test]
    fn usage_codex_invalid_or_mismatched_snapshots_never_become_turn_counts() {
        for (i, bad) in [
            update("prior", 1000),
            update("right", 890),
            update("right", 920),
            json!({"turnId":"right","tokenUsage":{"total":{"totalTokens":5}}}),
        ]
        .iter()
        .enumerate()
        {
            let tid = format!("invalid-usage-{i}");
            open_resumed(&tid);
            codex_note_total(&tid, bad);
            let u = codex_turn_completed(&tid).unwrap();
            assert!(u.tokens.is_empty() && u.note.is_some());
            codex_thread_forget(&tid);
        }
        let tid = "usage-decreasing";
        open_resumed(tid);
        codex_note_total(tid, &update("right", 1100));
        codex_note_total(tid, &update("right", 1000));
        assert!(codex_turn_completed(tid).unwrap().tokens.is_empty());
        codex_thread_forget(tid);
    }

    #[test]
    fn usage_codex_reroute_is_scoped_to_turn() {
        let tid = "reroute-usage";
        open_resumed(tid);
        codex_rerouted(&json!({"threadId":tid,"turnId":"right","toModel":"substitute"}));
        codex_note_total(tid, &update("right", 1000));
        assert_eq!(
            codex_turn_completed(tid).unwrap().model.as_deref(),
            Some("substitute")
        );
        codex_turn_started(tid, "demo", None);
        assert_eq!(
            codex_turn_completed(tid).unwrap().model.as_deref(),
            Some("selected")
        );
        codex_thread_forget(tid);
    }
}
