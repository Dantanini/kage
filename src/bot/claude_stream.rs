
use serde::Deserialize;

/// One line of the stream, reduced to what kage acts on.
#[derive(Debug, Clone, PartialEq)]
pub enum ClaudeEvent {
    /// Session metadata, first line of a healthy stream.
    Init { session_id: Option<String> },
    /// A piece of the answer as it is generated.
    TextDelta(String),
    /// Something that is not answer text happened at the top level: a new
    /// assistant message began, or a tool call did. Whatever text comes next
    /// is a new paragraph, not a continuation — see [`SeamJoiner`].
    TextBreak,
    /// A top-level tool call started. It is both a text seam and a progress
    /// signal; the dispatcher maps the vendor name into [`PhaseEvent`].
    ToolUse(String),
    /// A model phase that already has a vendor-neutral representation.
    Phase(crate::bot::dispatcher::PhaseEvent),
    /// The vendor is retrying. `error` is a **category**, not prose.
    ApiRetry {
        error: String,
        attempt: u32,
        max_retries: u32,
        /// HTTP status, absent for connection errors with no response.
        status: Option<u64>,
    },
    /// Quota telemetry. Not an error — claude emits this on a healthy turn
    /// too, with `status: "allowed"`. `resets_at` is a real unix timestamp,
    /// which is the first structured recovery time kage has ever had.
    RateLimit {
        status: String,
        limit_type: String,
        resets_at: Option<i64>,
        quota: Option<crate::bot::quota::QuotaSnapshot>,
    },
    ApiError {
        /// `authentication_failed`, `billing_error`, … — never prose.
        category: String,
        /// HTTP status; absent when the CLI never reached the API
        /// (not logged in at all).
        status: Option<u64>,
    },
    /// Final line: the whole answer plus metadata.
    Final {
        text: String,
        is_error: bool,
        /// HTTP status behind an error `result`, when the line carries one.
        api_error_status: Option<u64>,
        session_id: Option<String>,
        /// First key of `modelUsage` — the model that actually answered.
        model: Option<String>,
        result_index: Option<u64>,
        incremental_models: Option<serde_json::Value>,
        /// Session-wide estimate. Never sum across turns.
        cost_usd: Option<f64>,
        /// Token counts from the `usage` object (PR-G).
        tokens: crate::usage::Tokens,
        /// Background subagents this turn started that never reported back
        /// (`subagent_stats` of the `result` line; see
        /// [`unreported_subagents`]). Zero for a turn that used none.
        unreported_subagents: u32,
    },
}

#[derive(Deserialize)]
struct Line {
    #[serde(default)]
    r#type: String,
    #[serde(default)]
    subtype: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    event: Option<serde_json::Value>,
    /// Set on lines that belong to a subagent. Its messages start and stop
    /// while the parent is mid-sentence, so they must not count as a seam.
    #[serde(default)]
    parent_tool_use_id: Option<String>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    attempt: Option<u32>,
    #[serde(default)]
    max_retries: Option<u32>,
    #[serde(default)]
    error_status: Option<u64>,
    /// stdout spells it snake_case. The session transcript on disk spells
    /// the same flag `isApiErrorMessage`; that is a different file.
    #[serde(default)]
    is_api_error_message: bool,
    #[serde(default)]
    api_error_status: Option<u64>,
    #[serde(default)]
    is_error: bool,
    #[serde(rename = "modelUsage", default)]
    model_usage: Option<serde_json::Value>,
    #[serde(default)]
    total_cost_usd: Option<f64>,
    #[serde(default)]
    result_index: Option<serde_json::Value>,
    #[serde(default)]
    model_usage_since_last_result: Option<serde_json::Value>,
    #[serde(default)]
    usage: Option<serde_json::Value>,
    #[serde(default)]
    rate_limit_info: Option<serde_json::Value>,
    #[serde(default)]
    subagent_stats: Option<serde_json::Value>,
}

/// How many background subagents a `result` line says were started but never
/// reported back: `spawned` minus those that completed, failed, or were
/// stopped on purpose (by the model through TaskStop, or by the user).
///
/// A subagent the CLI itself stopped (`killed.system`, e.g. at the `-p`
/// background wait ceiling) still counts as unreported — its work never came
/// back. Read from the structured counters, never from prose.
pub fn unreported_subagents(stats: &serde_json::Value) -> u32 {
    let n = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
    let killed = stats.get("killed").cloned().unwrap_or_default();
    let done = n(stats, "completed")
        + n(stats, "failed")
        + n(&killed, "parent")
        + n(&killed, "user");
    u32::try_from(n(stats, "spawned").saturating_sub(done)).unwrap_or(u32::MAX)
}

/// The sentence appended to a reply when the turn ended while `n` background
/// subagents had not reported back. Empty for `n == 0`.
pub fn subagent_wait_tail(n: u32) -> String {
    if n == 0 {
        return String::new();
    }
    format!("\n\n（注意：這一輪結束時還有 {n} 個背景子代理沒回報，它們的結果可能不完整，需要時請再問一次。）")
}

/// Tracks whether a turn still has subagents working, from the structured
/// stream events only (event types, tool names, ids — never prose).
///
/// Two kinds count: a foreground `Agent`/`Task` tool call whose `tool_result`
/// has not arrived, and a background task that was started and has not been
/// reported finished. While either is open the turn is still doing work even
/// though stdout is silent.
#[derive(Debug, Default)]
pub struct SubagentTracker {
    foreground: std::collections::HashSet<String>,
    background: std::collections::HashSet<String>,
    reported: bool,
}

impl SubagentTracker {
    /// Like [`observe`](Self::observe), but only says something when the
    /// running/not-running answer flips since the last call.
    pub fn observe_change(&mut self, line: &str) -> Option<bool> {
        let running = self.observe(line);
        (running != std::mem::replace(&mut self.reported, running)).then_some(running)
    }

    /// Feed one NDJSON line; returns whether any subagent is still running.
    pub fn observe(&mut self, line: &str) -> bool {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            return self.active();
        };
        let text = |x: &serde_json::Value, k: &str| x.get(k).and_then(|s| s.as_str()).map(str::to_owned);
        match v.get("type").and_then(|t| t.as_str()) {
            Some("system") => match v.get("subtype").and_then(|t| t.as_str()) {
                Some("task_started") => {
                    // Background shells are tasks too; only a subagent counts.
                    if text(&v, "task_type").as_deref() != Some("local_agent") {
                        return self.active();
                    }
                    if let Some(id) = text(&v, "task_id") {
                        self.background.insert(id);
                    }
                }
                Some("task_updated") => {
                    let status = v.pointer("/patch/status").and_then(|s| s.as_str());
                    if matches!(status, Some("completed" | "failed" | "killed" | "stopped" | "cancelled")) {
                        if let Some(id) = text(&v, "task_id") {
                            self.background.remove(&id);
                        }
                    }
                }
                Some("task_notification") => {
                    if let Some(id) = text(&v, "task_id") {
                        self.background.remove(&id);
                    }
                }
                Some("background_tasks_changed") => {
                    if let Some(tasks) = v.get("tasks").and_then(|t| t.as_array()) {
                        self.background =
                            tasks
                                .iter()
                                .filter(|t| text(t, "task_type").as_deref() == Some("local_agent"))
                                .filter_map(|t| text(t, "task_id"))
                                .collect();
                    }
                }
                _ => {}
            },
            Some("assistant") if v.get("parent_tool_use_id").map_or(true, |p| p.is_null()) => {
                for block in v.pointer("/message/content").and_then(|c| c.as_array()).into_iter().flatten() {
                    let is_call = block.get("type").and_then(|t| t.as_str()) == Some("tool_use");
                    let is_agent = matches!(text(block, "name").as_deref(), Some("Agent" | "Task"));
                    let in_background = block
                        .pointer("/input/run_in_background")
                        .and_then(|b| b.as_bool())
                        .unwrap_or(false);
                    if is_call && is_agent && !in_background {
                        if let Some(id) = text(block, "id") {
                            self.foreground.insert(id);
                        }
                    }
                }
            }
            Some("user") => {
                for block in v.pointer("/message/content").and_then(|c| c.as_array()).into_iter().flatten() {
                    if block.get("type").and_then(|t| t.as_str()) == Some("tool_result") {
                        if let Some(id) = text(block, "tool_use_id") {
                            self.foreground.remove(&id);
                        }
                    }
                }
            }
            // A result closes the turn it belongs to: nothing in the
            // foreground can still be waiting on a reply.
            Some("result") => self.foreground.clear(),
            _ => {}
        }
        self.active()
    }

    pub fn active(&self) -> bool {
        !self.foreground.is_empty() || !self.background.is_empty()
    }
}

/// Parse one NDJSON line.
///
/// `None` for anything kage does not act on — including malformed JSON and
/// blank lines. A stream is a live feed from another program; **a line we
/// cannot read must cost nothing**, because the alternative is dropping an
/// answer that was otherwise fine.
pub fn parse_event(line: &str) -> Option<ClaudeEvent> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let parsed: Line = serde_json::from_str(line).ok()?;

    match parsed.r#type.as_str() {
        "stream_event" => {
            let event = parsed.event.as_ref()?;
            let event_type = event.get("type").and_then(|t| t.as_str());
            // Top level only: a subagent's messages are not this answer's and
            // must not overwrite the parent turn's user-facing progress.
            if parsed.parent_tool_use_id.is_none() {
                match event_type {
                    Some("message_start") => return Some(ClaudeEvent::TextBreak),
                    Some("content_block_start") => {
                        let block = event.get("content_block")?;
                        match block.get("type").and_then(|t| t.as_str()) {
                            Some("tool_use") => {
                                let name = block
                                    .get("name")
                                    .and_then(|n| n.as_str())
                                    .unwrap_or("tool")
                                    .to_string();
                                return Some(ClaudeEvent::ToolUse(name));
                            }
                            Some("thinking") => {
                                return Some(ClaudeEvent::Phase(
                                    crate::bot::dispatcher::PhaseEvent::Reasoning,
                                ));
                            }
                            Some("text") => {
                                return Some(ClaudeEvent::Phase(
                                    crate::bot::dispatcher::PhaseEvent::WritingReply,
                                ));
                            }
                            _ => return None,
                        }
                    }
                    Some("message_stop") => {
                        return Some(ClaudeEvent::Phase(
                            crate::bot::dispatcher::PhaseEvent::Idle,
                        ));
                    }
                    _ => {}
                }
            }
            let delta = event.get("delta")?;
            if delta.get("type")?.as_str()? != "text_delta" {
                return None;
            }
            let text = delta.get("text")?.as_str()?;
            // An empty delta is legal and carries nothing; forwarding it would
            // make the pump edit the message to the same value it already has.
            if text.is_empty() {
                return None;
            }
            Some(ClaudeEvent::TextDelta(text.to_string()))
        }
        "system" if parsed.subtype == "init" => Some(ClaudeEvent::Init {
            session_id: parsed.session_id,
        }),
        "system" if parsed.subtype == "api_retry" => Some(ClaudeEvent::ApiRetry {
            error: parsed.error.unwrap_or_else(|| "unknown".into()),
            attempt: parsed.attempt.unwrap_or(0),
            max_retries: parsed.max_retries.unwrap_or(0),
            status: parsed.error_status,
        }),
        "rate_limit_event" => {
            let info = parsed.rate_limit_info.as_ref()?;
            Some(ClaudeEvent::RateLimit {
                status: info.get("status")?.as_str()?.to_string(),
                limit_type: info
                    .get("rateLimitType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
                resets_at: info.get("resetsAt").and_then(|v| v.as_i64()),
                quota: crate::bot::quota::from_claude(info),
            })
        }
        // Top level only: a subagent's API error comes back to the parent
        // as a tool result and the parent turn carries on.
        "assistant" if parsed.is_api_error_message && parsed.parent_tool_use_id.is_none() => {
            Some(ClaudeEvent::ApiError {
                category: parsed.error.unwrap_or_else(|| "unknown".into()),
                status: parsed.api_error_status,
            })
        }
        "result" => Some(ClaudeEvent::Final {
            text: parsed.result.unwrap_or_default(),
            is_error: parsed.is_error,
            api_error_status: parsed.api_error_status,
            session_id: parsed.session_id,
            model: parsed.model_usage.as_ref().and_then(pick_answering_model),
            result_index: parsed.result_index.as_ref().and_then(|v| v.as_u64()),
            incremental_models: parsed.model_usage_since_last_result,
            cost_usd: parsed.total_cost_usd,
            tokens: parsed
                .usage
                .as_ref()
                .map(crate::usage::from_claude_usage)
                .unwrap_or_default(),
            unreported_subagents: parsed
                .subagent_stats
                .as_ref()
                .map(unreported_subagents)
                .unwrap_or(0),
        }),
        _ => None,
    }
}

/// Puts back the paragraph break the wire format drops between two pieces of
/// answer text (module doc: *The seam*).
///
/// Lives here rather than in the pump because only this side knows a seam
/// happened — by the time text reaches the pump it is an undifferentiated
/// stream of characters.
///
/// The break is inserted **only at a seam**, never inside a run of deltas, and
/// only in front of text that actually arrives: a turn that ends on a tool call
/// gains no trailing blank lines.
#[derive(Debug, Default)]
pub struct SeamJoiner {
    /// How many `\n` the forwarded text currently ends with, capped at two.
    trailing_newlines: usize,
    /// Whether any answer text has been forwarded this turn. The first text of
    /// a turn always follows a `message_start`; that one is not a seam.
    started: bool,
    /// A [`ClaudeEvent::TextBreak`] arrived since the last forwarded text.
    break_pending: bool,
}

impl SeamJoiner {
    /// Record a [`ClaudeEvent::TextBreak`].
    pub fn on_break(&mut self) {
        if self.started {
            self.break_pending = true;
        }
    }

    /// Take one text delta, return what should be forwarded in its place.
    pub fn on_text(&mut self, delta: String) -> String {
        let out = if self.break_pending {
            // Top up to one blank line; never stack on newlines the model
            // already wrote on either side of the seam.
            let leading = delta.chars().take_while(|c| *c == '\n').count();
            let have = (self.trailing_newlines + leading).min(2);
            let mut joined = "\n".repeat(2 - have);
            joined.push_str(&delta);
            joined
        } else {
            delta
        };
        self.break_pending = false;
        self.started = true;

        let tail = out.chars().rev().take_while(|c| *c == '\n').count();
        self.trailing_newlines = if tail == out.chars().count() {
            // Nothing but newlines: they extend the run already there.
            (self.trailing_newlines + tail).min(2)
        } else {
            tail.min(2)
        };
        out
    }
}

/// Which model in `modelUsage` actually wrote the answer.
///
/// 🔴 **Not the first key.** `claude_cli_dispatcher` has assumed since R22 that
/// `modelUsage` is "a single-key object" and taken `keys().next()`. A real turn
/// captured the sample date has two:
///
/// ```text
/// claude-haiku-4-5-20251001   in=531  out=16   $0.000611
/// claude-opus-5[1m]           in=2    out=89   $0.183525
/// ```
///
/// haiku is a helper; opus wrote the reply. Map iteration order put haiku
/// first, so **the reply tag has been naming the wrong model.**
///
/// Picks the largest `outputTokens`: the answer is the text that was
/// generated, so the model that generated the most of it is the one that
/// answered. Falls back to the first key when no usage numbers are present.
pub fn pick_answering_model(model_usage: &serde_json::Value) -> Option<String> {
    let obj = model_usage.as_object()?;
    obj.iter()
        .max_by_key(|(_, v)| v.get("outputTokens").and_then(|t| t.as_u64()).unwrap_or(0))
        .map(|(k, _)| k.clone())
}

/// Is this retry category one that clears on its own?
///
/// The point of this function is that it takes a **category**, not prose. Kept
/// narrow for the same reason as the string version it replaces: retrying a
/// permanent failure just doubles the wait before the same failure.
pub fn category_is_transient(error: &str) -> bool {
    matches!(error, "overloaded" | "server_error" | "rate_limit")
}

pub fn category_is_fatal(error: &str) -> bool {
    matches!(
        error,
        "authentication_failed" | "billing_error" | "invalid_request" | "model_not_found"
    )
}

#[derive(Debug, Default)]
pub struct TerminalApiError(Option<(String, Option<u64>)>);

impl TerminalApiError {
    /// Feed every parsed event of the turn, in order.
    pub fn observe(&mut self, event: &ClaudeEvent) {
        match event {
            ClaudeEvent::ApiError { category, status } => {
                self.0 = Some((category.clone(), *status));
            }
            ClaudeEvent::Final { is_error: false, .. } => self.0 = None,
            _ => {}
        }
    }

    /// The category and status, only when no retry can fix it
    /// ([`category_is_fatal`]). Everything else keeps its existing path.
    pub fn fatal(&self) -> Option<(String, Option<u64>)> {
        self.0.clone().filter(|(category, _)| category_is_fatal(category))
    }
}

/// Claude's word for a limit's state, in kage's terms. `None` for a word kage
/// does not know: it is not treated as good news or bad.
pub fn limit_state(status: &str) -> Option<crate::bot::usage_limit::LimitState> {
    use crate::bot::usage_limit::LimitState;
    match status {
        "allowed" => Some(LimitState::Clear),
        "allowed_warning" => Some(LimitState::Near),
        "rejected" => Some(LimitState::Reached),
        _ => None,
    }
}

/// A turn refused because a usage limit was reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRefusal {
    /// Unix seconds at which the limit resets, when claude said.
    pub resets_at: Option<i64>,
    /// Claude's own sentence. For people, never for control flow.
    pub raw: String,
}

/// Tells a turn that ran into a usage limit from any other failed turn.
///
/// Neither half is enough alone: a `rejected` limit can be followed by a
/// normal answer (extra usage is on), and a 429 while no limit is `rejected`
/// — a warning included — is a burst of requests, which clears in minutes.
#[derive(Debug, Default)]
pub struct UsageLimitWatch {
    /// Set by a `rejected` limit event: the reset time it carried.
    rejected: Option<Option<i64>>,
    api_error: Option<(String, Option<u64>)>,
    /// The last `result` line: whether it reads as a refusal (an error whose
    /// status, if it has one, is 429), and its text.
    last: Option<(bool, String)>,
}

impl UsageLimitWatch {
    /// Feed every parsed event of the turn, in order.
    pub fn observe(&mut self, event: &ClaudeEvent) {
        match event {
            ClaudeEvent::RateLimit { status, resets_at, .. } => {
                if limit_state(status) == Some(crate::bot::usage_limit::LimitState::Reached) {
                    self.rejected = Some(*resets_at);
                }
            }
            ClaudeEvent::ApiError { category, status } => {
                self.api_error = Some((category.clone(), *status));
            }
            ClaudeEvent::Final { is_error, api_error_status, text, .. } => {
                if !is_error {
                    self.api_error = None;
                }
                let refused = *is_error && api_error_status.is_none_or(|status| status == 429);
                self.last = Some((refused, text.clone()));
            }
            _ => {}
        }
    }

    /// Whether a limit was `rejected` at any point — the turn may still answer.
    pub fn saw_rejection(&self) -> bool {
        self.rejected.is_some()
    }

    /// The refusal, when that is what ended the turn. `exit_failed` is the
    /// process's own verdict, for a stream that stopped without saying.
    pub fn refusal(&self, exit_failed: bool) -> Option<UsageRefusal> {
        let resets_at = self.rejected?;
        let refused = match &self.api_error {
            Some((category, status)) => category == "rate_limit" || *status == Some(429),
            None => self.last.as_ref().map_or(exit_failed, |(refused, _)| *refused),
        };
        let said = self.last.as_ref().map(|(_, text)| text.trim()).filter(|t| !t.is_empty());
        refused.then(|| UsageRefusal {
            resets_at,
            raw: said.unwrap_or("（廠商沒有附說明）").to_string(),
        })
    }
}

/// [`TerminalApiError`] over a whole captured stdout — for the path that
/// collects the stream and reads it afterwards.
pub fn fatal_api_error(stdout: &str) -> Option<(String, Option<u64>)> {
    let mut terminal = TerminalApiError::default();
    for event in stdout.lines().filter_map(parse_event) {
        terminal.observe(&event);
    }
    terminal.fatal()
}

/// Recognize genuine streamed generation/tool activity, without exposing thinking.
pub fn is_activity(line: &str) -> bool {
    if matches!(parse_event(line), Some(ClaudeEvent::TextDelta(_) | ClaudeEvent::ToolUse(_) | ClaudeEvent::Phase(_))) { return true; }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else { return false; };
    if value.get("type").and_then(|v| v.as_str()) != Some("stream_event") { return false; }
    let delta = value.pointer("/event/delta");
    let key = match delta.and_then(|d| d.get("type")).and_then(|t| t.as_str()) {
        Some("thinking_delta") => "thinking",
        Some("input_json_delta") => "partial_json",
        _ => return false,
    };
    delta.and_then(|d| d.get(key)).and_then(|s| s.as_str()).is_some_and(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_delta_is_the_piece_of_answer() {
        let line = r#"{"type":"stream_event","event":{"delta":{"type":"text_delta","text":"早安"}}}"#;
        assert_eq!(
            parse_event(line),
            Some(ClaudeEvent::TextDelta("早安".into()))
        );
    }

    #[test]
    fn a_non_text_delta_is_not_answer_text() {
        // thinking / input_json deltas share the envelope but are not the reply.
        let line = r#"{"type":"stream_event","event":{"delta":{"type":"thinking_delta","thinking":"…"}}}"#;
        assert_eq!(parse_event(line), None);
    }

    #[test]
    fn an_empty_delta_is_dropped() {
        let line = r#"{"type":"stream_event","event":{"delta":{"type":"text_delta","text":""}}}"#;
        assert_eq!(
            parse_event(line),
            None,
            "空的 delta 會讓 pump 把訊息編輯成一模一樣的內容，白花一次 API 額度"
        );
    }

    #[test]
    fn the_final_line_carries_token_usage() {
        let line = r#"{"type":"result","result":"x","usage":{"input_tokens":12,
            "cache_creation_input_tokens":100,"cache_read_input_tokens":9000,"output_tokens":345},
            "total_cost_usd":0.5}"#;
        match parse_event(line) {
            Some(ClaudeEvent::Final { tokens, .. }) => {
                assert_eq!(tokens.input, Some(112));
                assert_eq!(tokens.cached_input, Some(9000));
                assert_eq!(tokens.output, Some(345));
            }
            other => panic!("expected Final, got {other:?}"),
        }
    }

    #[test]
    fn the_final_line_carries_text_session_and_model() {
        let line = r#"{"type":"result","result":"完整回覆","session_id":"abc-123",
            "modelUsage":{"claude-opus-4-7":{"inputTokens":10}},"total_cost_usd":0.0123}"#;
        match parse_event(line) {
            Some(ClaudeEvent::Final { text, session_id, model, cost_usd, .. }) => {
                assert_eq!(text, "完整回覆");
                assert_eq!(session_id.as_deref(), Some("abc-123"));
                assert_eq!(model.as_deref(), Some("claude-opus-4-7"));
                assert_eq!(cost_usd, Some(0.0123));
            }
            other => panic!("expected Final, got {other:?}"),
        }
    }

    #[test]
    fn init_carries_the_session_id() {
        let line = r#"{"type":"system","subtype":"init","session_id":"s-1"}"#;
        assert_eq!(
            parse_event(line),
            Some(ClaudeEvent::Init { session_id: Some("s-1".into()) })
        );
    }

    #[test]
    fn api_retry_gives_a_category_not_prose() {
        let line = r#"{"type":"system","subtype":"api_retry","attempt":1,
            "max_retries":3,"retry_delay_ms":2000,"error_status":529,"error":"overloaded"}"#;
        match parse_event(line) {
            Some(ClaudeEvent::ApiRetry { error, attempt, max_retries, status }) => {
                assert_eq!(error, "overloaded");
                assert_eq!(attempt, 1);
                assert_eq!(max_retries, 3);
                assert_eq!(status, Some(529));
            }
            other => panic!("expected ApiRetry, got {other:?}"),
        }
    }

    #[test]
    fn fatal_categories_are_the_ones_a_retry_cannot_fix() {
        for f in ["authentication_failed", "billing_error", "invalid_request", "model_not_found"] {
            assert!(category_is_fatal(f), "{f} 重試不會變好，只會燒掉 10 次重試預算");
            assert!(!category_is_transient(f), "{f} 不可能同時是暫時性");
        }
        for t in ["overloaded", "server_error", "rate_limit"] {
            assert!(!category_is_fatal(t), "{t} 是暫時性，該等、不該砍");
        }
    }

    #[test]
    fn transient_categories_are_the_ones_worth_waiting_for() {
        for t in ["overloaded", "server_error", "rate_limit"] {
            assert!(category_is_transient(t), "{t} 應該算暫時性");
        }
        for p in ["authentication_failed", "billing_error", "invalid_request", "model_not_found"] {
            assert!(
                !category_is_transient(p),
                "{p} 重試只是把同一個失敗再等一次"
            );
        }
    }


    const REAL_SEAM: &[&str] = &[
        r#"{"type":"stream_event","event":{"type":"message_start"},"parent_tool_use_id":null}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}},"parent_tool_use_id":null}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}},"parent_tool_use_id":null}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"我先去查一下，"}},"parent_tool_use_id":null}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"馬上回你。"}},"parent_tool_use_id":null}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}},"parent_tool_use_id":null}"#,
        r#"{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"tool_use"}},"parent_tool_use_id":null}"#,
        r#"{"type":"stream_event","event":{"type":"message_stop"},"parent_tool_use_id":null}"#,
        r#"{"type":"user","message":{"role":"user","content":[]},"parent_tool_use_id":null}"#,
        r#"{"type":"stream_event","event":{"type":"message_start"},"parent_tool_use_id":null}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"parent_tool_use_id":null}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"[KAGE_SPLIT]\n\n結果"}},"parent_tool_use_id":null}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"是 hi"}},"parent_tool_use_id":null}"#,
    ];

    /// Run lines through the parser and the joiner the way the dispatcher does.
    fn forwarded(lines: &[&str]) -> String {
        let mut seam = SeamJoiner::default();
        let mut out = String::new();
        for line in lines {
            match parse_event(line) {
                Some(ClaudeEvent::TextDelta(d)) => out.push_str(&seam.on_text(d)),
                Some(ClaudeEvent::TextBreak) => seam.on_break(),
                Some(ClaudeEvent::ToolUse(_)) => seam.on_break(),
                _ => {}
            }
        }
        out
    }

    #[test]
    fn a_new_message_and_a_tool_call_are_seams() {
        let start = r#"{"type":"stream_event","event":{"type":"message_start"},"parent_tool_use_id":null}"#;
        assert_eq!(parse_event(start), Some(ClaudeEvent::TextBreak));
        let tool = r#"{"type":"stream_event","event":{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"t","name":"Bash","input":{}}}}"#;
        assert_eq!(
            parse_event(tool),
            Some(ClaudeEvent::ToolUse("Bash".to_string()))
        );
    }

    /// Two text blocks back to back inside one message are one sentence that
    /// the API happened to deliver in two blocks. A break there would cut it.
    #[test]
    fn text_and_thinking_blocks_surface_vendor_neutral_phases() {
        let text = r#"{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"text"}}}"#;
        assert_eq!(
            parse_event(text),
            Some(ClaudeEvent::Phase(
                crate::bot::dispatcher::PhaseEvent::WritingReply
            ))
        );
        let thinking = r#"{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"thinking"}}}"#;
        assert_eq!(
            parse_event(thinking),
            Some(ClaudeEvent::Phase(
                crate::bot::dispatcher::PhaseEvent::Reasoning
            ))
        );
    }

    /// A subagent's messages start and stop while the parent is mid-sentence.
    #[test]
    fn a_subagents_message_is_not_a_seam() {
        let line = r#"{"type":"stream_event","event":{"type":"message_start"},"parent_tool_use_id":"toolu_SAMPLE00001"}"#;
        assert_eq!(parse_event(line), None);
    }

    /// Regression for a split marker appended to forwarded text.
    /// 「…馬上回你。[KAGE_SPLIT]」 and the marker reached the screen.
    #[test]
    fn text_after_a_tool_call_starts_a_new_paragraph() {
        let text = forwarded(REAL_SEAM);
        assert_eq!(text, "我先去查一下，馬上回你。\n\n[KAGE_SPLIT]\n\n結果是 hi");
        let marker_lines: Vec<&str> = text.lines().filter(|l| l.contains("KAGE_SPLIT")).collect();
        assert_eq!(marker_lines, vec!["[KAGE_SPLIT]"], "標記必須自己一行，pump 才認得");
    }

    #[test]
    fn a_second_message_with_no_tool_call_before_it_is_still_a_new_paragraph() {
        let lines = [
            r#"{"type":"stream_event","event":{"type":"message_start"},"parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"子代理在跑了，請稍候。"}},"parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"message_stop"},"parent_tool_use_id":null}"#,
            r#"{"type":"result","result":"子代理在跑了，請稍候。","session_id":"s-1"}"#,
            r#"{"type":"stream_event","event":{"type":"message_start"},"parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"答案是 2。"}},"parent_tool_use_id":null}"#,
        ];
        assert_eq!(forwarded(&lines), "子代理在跑了，請稍候。\n\n答案是 2。");
    }

    #[test]
    fn the_first_text_of_a_turn_gets_no_break() {
        // Every turn opens with `message_start`; that one is not a seam.
        let mut seam = SeamJoiner::default();
        seam.on_break();
        assert_eq!(seam.on_text("早安".into()), "早安");
    }

    #[test]
    fn deltas_inside_one_block_are_never_separated() {
        let mut seam = SeamJoiner::default();
        let got: String = ["早", "安，", "今天"].iter().map(|d| seam.on_text(d.to_string())).collect();
        assert_eq!(got, "早安，今天");
    }

    #[test]
    fn the_break_tops_up_newlines_instead_of_stacking_them() {
        for (before, after, want) in [
            ("甲", "乙", "甲\n\n乙"),
            ("甲\n", "乙", "甲\n\n乙"),
            ("甲\n\n", "乙", "甲\n\n乙"),
            ("甲", "\n乙", "甲\n\n乙"),
            ("甲", "\n\n乙", "甲\n\n乙"),
            ("甲\n", "\n乙", "甲\n\n乙"),
        ] {
            let mut seam = SeamJoiner::default();
            let mut got = seam.on_text(before.to_string());
            seam.on_break();
            got.push_str(&seam.on_text(after.to_string()));
            assert_eq!(got, want, "before={before:?} after={after:?}");
        }
    }

    #[test]
    fn a_turn_that_ends_on_a_tool_call_gains_no_trailing_blank_lines() {
        let mut seam = SeamJoiner::default();
        let got = seam.on_text("我去查".into());
        seam.on_break();
        assert_eq!(got, "我去查");
    }

    /// Several tool calls in a row are one seam, not one blank line each.
    #[test]
    fn many_breaks_in_a_row_are_one_break() {
        let mut seam = SeamJoiner::default();
        let mut got = seam.on_text("甲".into());
        for _ in 0..5 {
            seam.on_break();
        }
        got.push_str(&seam.on_text("乙".into()));
        assert_eq!(got, "甲\n\n乙");
    }

    /// 呼叫端守衛：joiner 寫得再對，dispatcher 沒接就等於沒有。
    ///
    /// 行為面由 `claude_cli_dispatcher` 的假 claude 端到端測試守；這條守的是
    /// 「兩個呼叫點都還在串流迴圈裡」，needle 在執行期組出來，免得測試原始碼
    /// 自己滿足自己。
    #[test]
    fn the_dispatcher_runs_every_delta_and_every_break_through_the_joiner() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let start = body.find("async fn dispatch_streaming").expect("streaming path exists");
        let tail = &body[start..];
        let end = tail.find("\n    async fn dispatch_with_effort").unwrap_or(tail.len());
        let streaming = &tail[..end];
        for call in ["on_text", "on_break"] {
            let needle = format!("seam.{call}(");
            assert!(
                streaming.contains(&needle),
                "dispatch_streaming 沒有呼叫 {needle}…) —— 接縫又會黏回去"
            );
        }
        let raw_forward = ["tx.send(Ok(", "d))"].concat();
        let joined_before_send = streaming
            .find(&format!("seam.{}(", "on_text"))
            .zip(streaming.find(&raw_forward))
            .map(|(join, send)| join < send)
            .unwrap_or(false);
        assert!(joined_before_send, "delta 要先過 joiner 才能送進 channel");
    }

    /// 呼叫端守衛：三個旗標缺一不可。
    ///
    /// `stream-json` 單獨用**不會**吐 partial text——只加它等於原本的行為外加
    /// 一層解析。少了 `--verbose` 也一樣拿不到。官方文件三個是一組。
    #[test]
    fn streaming_asks_for_all_three_flags() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let f = body
            .find("async fn dispatch_streaming")
            .expect("claude 應該實作原生串流，不能只靠 trait 的假串流");
        let tail = &body[f..];
        let end = tail.find("\n    async fn dispatch_with_effort").unwrap_or(tail.len());
        let arm = &tail[..end];

        for flag in ["stream-json", "--verbose", "--include-partial-messages"] {
            assert!(
                arm.contains(flag),
                "{flag} 沒帶上——這三個是一組，少一個就拿不到逐塊文字"
            );
        }
    }

    /// 呼叫端守衛：串流與非串流必須共用同一份指令建構。
    ///
    /// 兩條路只能差在 `--output-format`。任何一邊自己拼 `--permission-mode`
    /// 或 `--system-prompt`，agent 的行為就會因為「呼叫端想不想要 delta」而不同
    /// ——那正是這個 repo 反覆出現的漂移。
    #[test]
    fn both_paths_build_the_command_the_same_way() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert_eq!(
            body.matches("self.base_command(").count(),
            2,
            "串流與非串流都要走 base_command，只差 output_format 這一個參數"
        );
        assert_eq!(
            body.matches(r#".arg("--permission-mode")"#).count(),
            1,
            "permission-mode 只能出現在共用的 base_command 裡"
        );
        assert_eq!(
            body.matches(r#".arg("--system-prompt")"#).count(),
            1,
            "system-prompt 只能出現在共用的 base_command 裡"
        );
    }

    /// Call-site guard for a pipe deadlock and an auth-error regression.
    ///
    /// A child that writes enough stderr blocks forever unless stderr is
    /// drained while stdout is streamed. The captured text must then reach
    /// `describe_cli_failure`, or OAuth expiry degrades back into an opaque
    /// "streamed no text" error and `/modelauth` is never suggested.
    #[test]
    fn native_streaming_drains_stderr_and_honours_a_failed_exit() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let start = body
            .find("async fn dispatch_streaming")
            .expect("native streaming implementation");
        let arm = &body[start..];
        assert!(arm.contains("child.stderr.take()"), "stderr pipe must be owned");
        assert!(
            arm.contains("drain_claude_stderr") && arm.contains("stderr_task"),
            "stderr must be drained concurrently, not after child.wait()"
        );
        assert!(
            arm.contains("!status.success()")
                && arm.contains("describe_cli_failure(code, &diagnostic_stdout, &stderr_text"),
            "a non-zero streamed CLI exit must stay an error and preserve its auth diagnostic"
        );
    }

    /// Synthetic stream with multiple model entries and rate-limit events.
    #[test]
    fn the_parser_handles_a_synthetic_stream() {
        let raw = include_str!("../../tests/fixtures/claude-stream-success.ndjson");
        let events: Vec<_> = raw.lines().filter_map(parse_event).collect();

        let text: String = events
            .iter()
            .filter_map(|e| match e {
                ClaudeEvent::TextDelta(d) => Some(d.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            text.contains("遞迴"),
            "串出來的字要拼得回原本的回答，實際拿到：{text:?}"
        );

        let final_ev = events
            .iter()
            .find(|e| matches!(e, ClaudeEvent::Final { .. }))
            .expect("模擬串流有最後那行 result");
        match final_ev {
            ClaudeEvent::Final { text: full, model, cost_usd, session_id, .. } => {
                assert!(full.starts_with("遞迴"), "result 要帶完整回覆");
                assert_eq!(
                    model.as_deref(),
                    Some("claude-opus-5[1m]"),
                    "要挑真正作答的模型，不是第一個 key（那是 haiku 助手）"
                );
                assert!(cost_usd.is_some_and(|c| c > 0.0), "成本要讀得到");
                assert!(session_id.is_some(), "session id 要讀得到，否則續不了");
            }
            _ => unreachable!(),
        }

        assert!(
            events.iter().any(|e| matches!(e, ClaudeEvent::RateLimit { .. })),
            "真實串流裡有 rate_limit_event，parser 不能把它當雜訊丟掉"
        );
        assert!(
            events.iter().any(|e| matches!(e, ClaudeEvent::Init { .. })),
            "第一行應該是 system/init"
        );
    }

    /// 這條是那個 bug 本身：**第一個 key 不是作答的模型。**
    #[test]
    fn the_answering_model_is_the_one_that_wrote_the_most() {
        let usage = serde_json::json!({
            "claude-haiku-4-5-20251001": {"inputTokens": 531, "outputTokens": 16},
            "claude-opus-5[1m]":         {"inputTokens": 2,   "outputTokens": 89}
        });
        assert_eq!(
            pick_answering_model(&usage).as_deref(),
            Some("claude-opus-5[1m]"),
            "haiku 只寫了 16 個 token，回覆是 opus 寫的"
        );
    }

    /// 呼叫端守衛：**兩條路都要用同一個挑法。**
    ///
    /// 我第一次補測試時只驗了 parser，結果把非串流那條改回 `keys().next()`
    /// 依然全綠——那條路是 R22 以來一直在跑的生產路徑，回覆標籤上的模型名就是
    /// 從那裡來的。**修了兩個地方、只測了一個，等於只修了一個。**
    #[test]
    fn both_paths_pick_the_model_the_same_way() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            body.contains("claude_stream::pick_answering_model"),
            "非串流路徑也要用共用的挑法，否則回覆標籤還是會顯示 haiku"
        );
        assert!(
            !body.contains("m.keys().next().cloned()"),
            "keys().next() 就是那個 bug —— modelUsage 不是單鍵物件"
        );
    }

    #[test]
    fn a_single_model_turn_still_resolves() {
        let usage = serde_json::json!({"claude-opus-5[1m]": {"outputTokens": 50}});
        assert_eq!(
            pick_answering_model(&usage).as_deref(),
            Some("claude-opus-5[1m]")
        );
    }

    #[test]
    fn a_healthy_rate_limit_event_is_not_an_error() {
        let line = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed",
            "resetsAt":1787455800,"rateLimitType":"five_hour"}}"#;
        match parse_event(line) {
            Some(ClaudeEvent::RateLimit { status, limit_type, resets_at, .. }) => {
                assert_eq!(status, "allowed");
                assert_eq!(limit_type, "five_hour");
                assert_eq!(resets_at, Some(1787455800));
            }
            other => panic!("expected RateLimit, got {other:?}"),
        }
    }

    #[test]
    fn garbage_costs_nothing() {
        for line in ["", "   ", "not json", "{", r#"{"type":"unknown"}"#, "null", "[]"] {
            assert_eq!(parse_event(line), None, "{line:?} 不該讓串流爆掉");
        }
    }

    #[test]
    fn a_result_without_model_usage_still_parses() {
        // Older builds and error results omit modelUsage; the text still matters.
        let line = r#"{"type":"result","result":"有回覆但沒有用量"}"#;
        match parse_event(line) {
            Some(ClaudeEvent::Final { text, model, cost_usd, .. }) => {
                assert_eq!(text, "有回覆但沒有用量");
                assert_eq!(model, None);
                assert_eq!(cost_usd, None);
            }
            other => panic!("expected Final, got {other:?}"),
        }
    }
    #[test]
    fn turn_controls_count_thinking_and_tool_input_but_not_retries() {
        assert!(is_activity(r#"{"type":"stream_event","event":{"delta":{"type":"thinking_delta","thinking":"working"}}}"#));
        assert!(is_activity(r#"{"type":"stream_event","event":{"delta":{"type":"input_json_delta","partial_json":"{"}}}"#));
        assert!(!is_activity(r#"{"type":"system","subtype":"api_retry","error":"overloaded"}"#));
        assert!(!is_activity(r#"{"type":"stream_event","event":{"delta":{"type":"thinking_delta","thinking":""}}}"#));
    }


    const NOT_LOGGED_IN: &str =
        include_str!("../../tests/fixtures/claude-stream-not-logged-in-2026-11-12.ndjson");
    const INVALID_API_KEY: &str =
        include_str!("../../tests/fixtures/claude-stream-invalid-api-key-2026-11-12.ndjson");

    /// Synthetic unauthenticated event stream using the wire field names.
    #[test]
    fn a_synthetic_not_logged_in_stream_carries_the_category() {
        let events: Vec<_> = NOT_LOGGED_IN.lines().filter_map(parse_event).collect();
        assert!(
            events.contains(&ClaudeEvent::ApiError {
                category: "authentication_failed".into(),
                status: None,
            }),
            "{events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, ClaudeEvent::Final { is_error: true, .. })),
            "失敗的 result 行 subtype 仍是 success，要靠 is_error 分辨：{events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, ClaudeEvent::TextDelta(_))),
            "這種失敗沒有任何串流文字，所以才會變成「沒有輸出」"
        );
        assert_eq!(
            fatal_api_error(NOT_LOGGED_IN),
            Some(("authentication_failed".to_string(), None))
        );
    }

    /// Synthetic rejected-key stream including the HTTP status code.
    #[test]
    fn a_synthetic_rejected_key_stream_carries_the_category_and_status() {
        assert_eq!(
            fatal_api_error(INVALID_API_KEY),
            Some(("authentication_failed".to_string(), Some(401)))
        );
    }

    #[test]
    fn a_healthy_real_stream_has_no_terminal_error() {
        let raw = include_str!("../../tests/fixtures/claude-stream-success.ndjson");
        assert_eq!(fatal_api_error(raw), None);
        assert!(
            raw.lines()
                .filter_map(parse_event)
                .any(|e| matches!(e, ClaudeEvent::Final { is_error: false, .. })),
            "正常回合的 result 行不是錯誤"
        );
    }

    /// Synthetic protocol examples.
    #[test]
    fn an_error_the_turn_recovered_from_is_forgotten() {
        let stdout = [
            r#"{"type":"assistant","message":{"model":"<synthetic>"},"parent_tool_use_id":null,"error":"authentication_failed","is_api_error_message":true}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"答案"}"#,
        ]
        .join("\n");
        assert_eq!(fatal_api_error(&stdout), None, "後面拿到答案了，就不是這一輪的結局");
    }

    #[test]
    fn a_subagents_api_error_is_not_the_turns() {
        let line = r#"{"type":"assistant","message":{"model":"<synthetic>"},"parent_tool_use_id":"toolu_1","error":"authentication_failed","is_api_error_message":true}"#;
        assert_eq!(parse_event(line), None);
    }

    #[test]
    fn only_categories_no_retry_can_fix_are_reported_as_fatal() {
        let ended_on = |category: &str| {
            fatal_api_error(&format!(
                r#"{{"type":"assistant","parent_tool_use_id":null,"error":"{category}","is_api_error_message":true}}"#
            ))
        };
        assert_eq!(ended_on("billing_error"), Some(("billing_error".to_string(), None)));
        assert_eq!(ended_on("overloaded"), None, "過載走原本的重試／忙線路徑");
        assert_eq!(ended_on("unknown"), None);
        // 一般的 assistant 行（模型自己的話）不是錯誤。
        assert_eq!(
            parse_event(r#"{"type":"assistant","message":{"model":"claude-x"},"parent_tool_use_id":null}"#),
            None
        );
    }

    /// 呼叫點：兩條 claude 路徑都要先看結構化類別，再輪到比對整段文字的
    /// `describe_cli_failure`。函式寫得再對，沒被呼叫就等於沒有。
    #[test]
    fn both_claude_paths_ask_for_the_category_before_grepping_prose() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let code: String = body
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");

        let read = code
            .find("claude_stream::fatal_api_error(&String::from_utf8_lossy(&output.stdout))")
            .expect("json 路徑要從整段輸出讀結構化類別");
        let cut = code
            .find("output.stdout = crate::bot::partial_output::claude_envelope_from_stream_metered(")
            .expect("json 路徑把 stdout 縮成 result 行的那一步");
        assert!(read < cut, "類別要在 stdout 被縮減之前讀");
        let collected = code
            .find("= terminal_api_error {")
            .expect("json 路徑要採用讀到的類別");
        let collected_prose = code
            .find("describe_cli_failure(output.status.code()")
            .expect("json 路徑的文字比對");
        assert!(cut < collected && collected < collected_prose, "類別要排在文字比對前面");

        // 邊收邊送的那條。
        let start = code.find("async fn dispatch_streaming").expect("串流實作");
        let arm = &code[start..];
        let observe = arm.find("terminal_error.observe(event)").expect("每個事件都要餵給追蹤器");
        let adopt = arm
            .find("fatal_upstream = terminal_error.fatal()")
            .expect("回合結束時要採用結構化類別");
        let close = arm.find("drop(tx)").expect("頻道關閉點");
        let prose = arm
            .find("describe_cli_failure(code, &diagnostic_stdout")
            .expect("串流路徑的文字比對");
        assert!(observe < adopt && adopt < close, "原因要在頻道關閉前送出去");
        assert!(adopt < prose, "類別要排在文字比對前面");
    }


    fn finals(raw: &str) -> Vec<(String, u32)> {
        raw.lines()
            .filter_map(parse_event)
            .filter_map(|e| match e {
                ClaudeEvent::Final { text, unreported_subagents, .. } => {
                    Some((text, unreported_subagents))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_subagent_that_reported_back_leaves_nothing_unreported() {
        let raw = include_str!("../../tests/fixtures/claude-stream-bg-subagent-reported-2026-11-30.ndjson");
        let f = finals(raw);
        assert_eq!(f.len(), 3, "the fixture contains three result lines: {f:?}");
        assert!(f.iter().all(|(_, n)| *n == 0), "{f:?}");
    }

    #[test]
    fn a_subagent_the_cli_gave_up_on_is_counted_as_unreported() {
        let raw = include_str!("../../tests/fixtures/claude-stream-bg-subagent-swept-2026-11-30.ndjson");
        let f = finals(raw);
        assert!(!f.is_empty());
        assert_eq!(f.last().unwrap().1, 1, "{f:?}");
    }

    #[test]
    fn unreported_counts_spawned_minus_everything_that_accounted_for_itself() {
        let v = |j: &str| serde_json::from_str::<serde_json::Value>(j).unwrap();
        assert_eq!(unreported_subagents(&v(r#"{"spawned":3,"completed":1,"failed":0,"killed":{"parent":0,"user":0,"system":0}}"#)), 2);
        // Stopped on purpose by the model or the user: accounted for.
        assert_eq!(unreported_subagents(&v(r#"{"spawned":3,"completed":1,"failed":1,"killed":{"parent":1,"user":0,"system":0}}"#)), 0);
        assert_eq!(unreported_subagents(&v(r#"{"spawned":2,"completed":0,"killed":{"user":2}}"#)), 0);
        // Stopped by the CLI itself: the work never came back.
        assert_eq!(unreported_subagents(&v(r#"{"spawned":2,"completed":1,"killed":{"system":1}}"#)), 1);
        // Missing or odd stats never invent a pending subagent.
        assert_eq!(unreported_subagents(&v(r#"{}"#)), 0);
        assert_eq!(unreported_subagents(&v(r#"{"spawned":1,"completed":5}"#)), 0);
    }

    #[test]
    fn the_tail_names_the_count_and_is_empty_for_none() {
        assert_eq!(subagent_wait_tail(0), "");
        let t = subagent_wait_tail(2);
        assert!(t.contains('2') && t.contains("子代理"), "{t}");
    }
    fn run_tracker(raw: &str) -> Vec<bool> {
        let mut t = SubagentTracker::default();
        raw.lines().map(|l| t.observe(l)).collect()
    }

    #[test]
    fn a_reported_background_subagent_is_running_until_its_completion_event() {
        let raw = include_str!("../../tests/fixtures/claude-stream-bg-subagent-reported-2026-11-30.ndjson");
        let states = run_tracker(raw);
        let lines: Vec<&str> = raw.lines().collect();
        let started = lines.iter().position(|l| l.contains("\"task_started\"")).unwrap();
        let updated = lines.iter().position(|l| l.contains("\"task_updated\"")).unwrap();
        // The CLI lists the task in `background_tasks_changed` just before
        // `task_started`, so it counts as running from that line on.
        let listed = lines.iter().position(|l| l.contains("\"background_tasks_changed\"")).unwrap();
        assert!(listed < started);
        assert!(!states[listed - 1], "nothing runs before the task is listed");
        assert!(states[listed..updated].iter().all(|r| *r), "running from listing to completion");
        assert!(!states[updated], "completed patch ends it");
        assert_eq!(states.last(), Some(&false));
    }

    #[test]
    fn a_background_shell_task_is_not_a_subagent() {
        let listed = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","task_type":"local_bash","description":"sleep"}]}"#;
        let started = r#"{"type":"system","subtype":"task_started","task_id":"b1","task_type":"local_bash","is_backgrounded":true}"#;
        let mut t = SubagentTracker::default();
        assert!(!t.observe(started), "a shell started in the background is not a subagent");
        assert!(!t.observe(listed), "nor is it one when only listed");
        let agent = r#"{"type":"system","subtype":"task_started","task_id":"a1","task_type":"local_agent"}"#;
        assert!(t.observe(agent));
    }

    #[test]
    fn observe_change_reports_only_transitions() {
        let start = r#"{"type":"system","subtype":"task_started","task_id":"a1","task_type":"local_agent"}"#;
        let noise = r#"{"type":"stream_event","event":{"type":"message_start"}}"#;
        let done = r#"{"type":"system","subtype":"task_notification","task_id":"a1"}"#;
        let mut t = SubagentTracker::default();
        assert_eq!(t.observe_change(noise), None);
        assert_eq!(t.observe_change(start), Some(true));
        assert_eq!(t.observe_change(noise), None, "still running is not a change");
        assert_eq!(t.observe_change(done), Some(false));
        assert_eq!(t.observe_change(done), None);
    }

    #[test]
    fn a_swept_background_subagent_stops_counting_once_the_cli_kills_it() {
        let raw = include_str!("../../tests/fixtures/claude-stream-bg-subagent-swept-2026-11-30.ndjson");
        let states = run_tracker(raw);
        assert!(states.iter().any(|r| *r), "running at some point");
        assert_eq!(states.last(), Some(&false), "nothing left after the sweep");
    }

    #[test]
    fn a_foreground_agent_call_runs_until_its_tool_result_arrives() {
        let call = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"toolu_fg","name":"Agent","input":{"prompt":"x"}}]}}"#;
        let other = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"toolu_r","name":"Read","input":{}}]}}"#;
        let result = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_fg","content":"done"}]}}"#;
        let mut t = SubagentTracker::default();
        assert!(!t.observe(other), "an ordinary tool is not a subagent");
        assert!(t.observe(call));
        assert!(t.observe(r#"{"type":"stream_event","event":{"type":"message_start"}}"#));
        assert!(!t.observe(result));
    }

    #[test]
    fn a_background_launch_call_does_not_wait_for_its_tool_result() {
        let call = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"toolu_bg","name":"Agent","input":{"run_in_background":true}}]}}"#;
        let mut t = SubagentTracker::default();
        assert!(!t.observe(call), "only the task_started event makes it count");
    }

    #[test]
    fn a_result_line_clears_unanswered_foreground_calls() {
        let call = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"toolu_fg","name":"Task","input":{}}]}}"#;
        let mut t = SubagentTracker::default();
        assert!(t.observe(call));
        assert!(!t.observe(r#"{"type":"result","result":"x"}"#));
    }
}
